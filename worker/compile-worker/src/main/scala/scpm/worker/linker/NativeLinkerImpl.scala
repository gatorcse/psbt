package scpm.worker.linker

import scala.scalanative.build.{ Build, Config, Discover, GC, LTO, Logger, Mode, NativeConfig }
import scala.scalanative.util.Scope
import scpm.worker.{ CompileStatus, Event, LinkNativeParams, LinkResult, NativeLinkerService }

import java.io.{ PrintWriter, StringWriter }
import java.nio.file.{ Files, Path }
import java.util.concurrent.atomic.AtomicBoolean
import scala.util.control.NonFatal

final class NativeLinkerImpl extends NativeLinkerService:
  override def link(id: Long, params: LinkNativeParams, cancelled: AtomicBoolean, emit: Event => Unit): LinkResult =
    val started = System.nanoTime()
    def elapsedMs: Long = (System.nanoTime() - started) / 1_000_000L
    if cancelled.get() then return LinkResult(CompileStatus.Cancelled, elapsedMs)

    val logger = new Logger:
      override def trace(msg: Throwable): Unit =
        val sw = StringWriter()
        msg.printStackTrace(PrintWriter(sw))
        emit(Event.Log(id, params.target, "error", sw.toString))

      override def debug(msg: String): Unit = ()
      override def info(msg: String): Unit = emit(Event.Log(id, params.target, "info", msg))
      override def warn(msg: String): Unit = emit(Event.Log(id, params.target, "warn", msg))
      override def error(msg: String): Unit = emit(Event.Log(id, params.target, "error", msg))

    try
      val baseDir = Path.of(params.baseDir)
      Files.createDirectories(baseDir)

      val mode = params.mode match
        case "release-fast" => Mode.releaseFast
        case "release-full" => Mode.releaseFull
        case "release-size" => Mode.releaseSize
        case _              => Mode.debug

      val lto = params.lto match
        case "thin" => LTO.thin
        case "full" => LTO.full
        case _      => LTO.none

      val gc = params.gc match
        case "commix" => GC.commix
        case "boehm"  => GC.boehm
        case "none"   => GC.none
        case _        => GC.immix

      val nativeConfig = NativeConfig.empty
        .withClang(Discover.clang())
        .withClangPP(Discover.clangpp())
        .withCompileOptions(Discover.compileOptions())
        .withLinkingOptions(Discover.linkingOptions())
        .withGC(gc)
        .withMode(mode)
        .withLTO(lto)

      val mainClass = if params.test then Some("scala.scalanative.testinterface.TestMain") else params.mainClass
      val cp = params.classpath.map(Path.of(_)).filter(Files.exists(_))
      val config = Config.empty
        .withBaseDir(baseDir)
        .withTestConfig(params.test)
        .withModuleName(params.moduleName)
        .withMainClass(mainClass)
        .withClassPath(cp)
        .withLogger(logger)
        .withCompilerConfig(nativeConfig)

      val binary = Scope { scope =>
        Build.buildCachedAwait(config)(using scope)
      }
      if cancelled.get() then return LinkResult(CompileStatus.Cancelled, elapsedMs)
      LinkResult(CompileStatus.Ok, elapsedMs, outputPath = Some(binary.toString))
    catch
      case NonFatal(e) =>
        val msg = Option(e.getMessage).filter(_.nonEmpty).getOrElse(e.toString)
        emit(Event.Log(id, params.target, "error", msg))
        LinkResult(CompileStatus.Failed, elapsedMs, message = Some(msg))
