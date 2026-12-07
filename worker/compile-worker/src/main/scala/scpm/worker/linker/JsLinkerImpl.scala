package scpm.worker.linker

import org.scalajs.linker.interface.{ ModuleInitializer, ModuleKind, StandardConfig }
import org.scalajs.linker.{ PathIRContainer, PathOutputDirectory, StandardImpl }
import org.scalajs.logging.{ Level, Logger }
import org.scalajs.testing.adapter.TestAdapterInitializer
import scpm.worker.{ CompileStatus, Event, JsLinkerService, LinkJsParams, LinkResult }

import java.io.{ PrintWriter, StringWriter }
import java.nio.charset.StandardCharsets.UTF_8
import java.nio.file.{ Files, Path }
import java.util.concurrent.atomic.AtomicBoolean
import scala.concurrent.Await
import scala.concurrent.ExecutionContext.Implicits.global
import scala.concurrent.duration.Duration
import scala.util.control.NonFatal

final class JsLinkerImpl extends JsLinkerService:
  override def link(id: Long, params: LinkJsParams, cancelled: AtomicBoolean, emit: Event => Unit): LinkResult =
    val started = System.nanoTime()
    def elapsedMs: Long = (System.nanoTime() - started) / 1_000_000L
    if cancelled.get() then return LinkResult(CompileStatus.Cancelled, elapsedMs)

    val logger = new Logger:
      override def log(level: Level, message: => String): Unit =
        val lvl = level match
          case Level.Error => "error"
          case Level.Warn  => "warn"
          case Level.Info  => "info"
          case Level.Debug => "debug"
        if level != Level.Debug then emit(Event.Log(id, params.target, lvl, message))

      override def trace(t: => Throwable): Unit =
        val sw = StringWriter()
        t.printStackTrace(PrintWriter(sw))
        emit(Event.Log(id, params.target, "error", sw.toString))

    try
      val outDir = Path.of(params.outputDir)
      Files.createDirectories(outDir)

      val moduleKind = params.moduleKind match
        case "esmodule" => ModuleKind.ESModule
        case "nomodule" => ModuleKind.NoModule
        case _          => ModuleKind.CommonJSModule

      val cfg = StandardConfig()
        .withModuleKind(moduleKind)
        .withOptimizer(params.optimizer)
        .withSourceMap(params.sourceMap)
        .withBatchMode(true)

      val initializers: Seq[ModuleInitializer] =
        if params.test then
          Seq(ModuleInitializer.mainMethod(TestAdapterInitializer.ModuleClassName, TestAdapterInitializer.MainMethodName))
        else params.mainClass.map(m => ModuleInitializer.mainMethodWithArgs(m, "main", params.args)).toSeq

      val cp = params.classpath.map(Path.of(_)).filter(Files.exists(_))
      val cache = StandardImpl.irFileCache().newCache
      val irFiles = Await.result(
        PathIRContainer.fromClasspath(cp).flatMap { case (containers, _) => cache.cached(containers) },
        Duration.Inf
      )
      if cancelled.get() then return LinkResult(CompileStatus.Cancelled, elapsedMs)

      val linker = StandardImpl.clearableLinker(cfg)
      val out = PathOutputDirectory(outDir)
      val report = Await.result(linker.link(irFiles, initializers, out, logger), Duration.Inf)
      if cancelled.get() then return LinkResult(CompileStatus.Cancelled, elapsedMs)

      // Write after `linker.link(...)` because `PathOutputDirectory` prunes files it did not emit;
      // ensures Node.js interprets CommonJS outputs as CJS even under an ancestor `"type": "module"`.
      if moduleKind == ModuleKind.CommonJSModule then
        Files.writeString(outDir.resolve("package.json"), "{\"type\":\"commonjs\"}\n", UTF_8)

      val entryName = report.publicModules.headOption.map(_.moduleFileName).getOrElse("main.js")
      LinkResult(CompileStatus.Ok, elapsedMs, outputPath = Some(outDir.resolve(entryName).toString))
    catch
      case NonFatal(e) =>
        val msg = Option(e.getMessage).filter(_.nonEmpty).getOrElse(e.toString)
        emit(Event.Log(id, params.target, "error", msg))
        LinkResult(CompileStatus.Failed, elapsedMs, message = Some(msg))
