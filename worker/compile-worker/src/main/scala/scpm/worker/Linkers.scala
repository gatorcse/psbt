package scpm.worker

import java.lang.reflect.InvocationTargetException
import java.net.URLClassLoader
import java.nio.file.{ Files, Path }
import java.util.concurrent.atomic.AtomicBoolean
import scala.annotation.tailrec
import scala.concurrent.duration.*

/**
 * Runs Scala.js and Scala Native linking by dynamically loading the workspace's locked linker
 * jars into an isolated, cached [[URLClassLoader]]. Nothing from the compile worker's own
 * classpath leaks into the linker class loader.
 */
final class Linkers(capacity: Int = 4):
  private val loaders = LeasingCache[Seq[Path], URLClassLoader](
    capacity,
    paths => URLClassLoader(paths.map(_.toUri.toURL).toArray, ClassLoader.getPlatformClassLoader),
    _.close()
  )

  def linkJs(id: Long, params: LinkJsParams, cancelled: AtomicBoolean, emit: Event => Unit): LinkJsResult =
    val startNanos = System.nanoTime()
    def elapsed = (System.nanoTime() - startNanos).nanos.toMillis
    if cancelled.get then return LinkJsResult(CompileStatus.Cancelled, elapsed)
    val linkerPaths = params.linkerClasspath.map(Path.of(_))
    try
      loaders.use(linkerPaths) { loader =>
        val reflect = Reflect(loader)
        val outputDir = Path.of(params.outputDir)
        Files.createDirectories(outputDir)

        // StandardConfig()
        val stdConfigCls = reflect.cls("org.scalajs.linker.interface.StandardConfig")
        var config: AnyRef = stdConfigCls.getMethod("apply").invoke(null)

        val moduleKindCls = reflect.cls("org.scalajs.linker.interface.ModuleKind")
        val moduleKind = params.moduleKind match
          case "commonjs" => reflect.module("org.scalajs.linker.interface.ModuleKind$CommonJSModule$")
          case "esmodule" => reflect.module("org.scalajs.linker.interface.ModuleKind$ESModule$")
          case _          => reflect.module("org.scalajs.linker.interface.ModuleKind$NoModule$")
        config = stdConfigCls.getMethod("withModuleKind", moduleKindCls).invoke(config, moduleKind)
        config = stdConfigCls.getMethod("withOptimizer", classOf[Boolean]).invoke(config, Boolean.box(params.optimize))
        config = stdConfigCls.getMethod("withMinify", classOf[Boolean]).invoke(config, Boolean.box(params.optimize))
        config = stdConfigCls.getMethod("withClosureCompilerIfAvailable", classOf[Boolean]).invoke(config, Boolean.box(false))
        config = stdConfigCls.getMethod("withSourceMap", classOf[Boolean]).invoke(config, Boolean.box(true))

        // ModuleInitializers
        val initCls = reflect.cls("org.scalajs.linker.interface.ModuleInitializer")
        val initializers: Seq[AnyRef] =
          if params.test then
            val tai = reflect.module("org.scalajs.testing.adapter.TestAdapterInitializer$")
            val modName = tai.getClass.getMethod("ModuleClassName").invoke(tai).asInstanceOf[String]
            val mainName = tai.getClass.getMethod("MainMethodName").invoke(tai).asInstanceOf[String]
            Seq(initCls.getMethod("mainMethod", classOf[String], classOf[String]).invoke(null, modName, mainName))
          else
            params.mainClass match
              case Some(mc) if params.args.isEmpty =>
                Seq(initCls.getMethod("mainMethodWithArgs", classOf[String], classOf[String]).invoke(null, mc, "main"))
              case Some(mc) =>
                val scalaListCls = reflect.cls("scala.collection.immutable.List")
                val scalaArgs = reflect.scalaList(params.args)
                Seq(
                  initCls
                    .getMethod("mainMethodWithArgs", classOf[String], classOf[String], scalaListCls)
                    .invoke(null, mc, "main", scalaArgs)
                )
              case None => Seq.empty

        val ec = reflect.executionContextGlobal()
        val ecCls = reflect.cls("scala.concurrent.ExecutionContext")
        val seqCls = reflect.cls("scala.collection.immutable.Seq")

        // PathIRContainer.fromClasspath(classpath, ec)
        val existingCp = params.classpath.map(Path.of(_)).filter(Files.exists(_))
        val pathIrCls = reflect.cls("org.scalajs.linker.PathIRContainer")
        val containersFuture = pathIrCls.getMethod("fromClasspath", seqCls, ecCls).invoke(null, reflect.scalaList(existingCp), ec)
        val containersTuple = reflect.awaitInf(containersFuture)
        val containers = containersTuple.getClass.getMethod("_1").invoke(containersTuple)

        // StandardImpl.irFileCache().newCache.cached(containers, ec)
        val stdImplCls = reflect.cls("org.scalajs.linker.StandardImpl")
        val irCache = stdImplCls.getMethod("irFileCache").invoke(null)
        val cache = irCache.getClass.getMethod("newCache").invoke(irCache)
        val irFiles =
          try
            val irFuture = cache.getClass.getMethod("cached", seqCls, ecCls).invoke(cache, containers, ec)
            reflect.awaitInf(irFuture)
          finally
            val _ = cache.getClass.getMethod("free").invoke(cache)

        // StandardImpl.linker(config).link(irFiles, initializers, PathOutputDirectory(outputDir), logger, ec)
        val linker = stdImplCls.getMethod("linker", stdConfigCls).invoke(null, config)
        val outDirObj = reflect.cls("org.scalajs.linker.PathOutputDirectory").getMethod("apply", classOf[Path]).invoke(null, outputDir)
        val outDirCls = reflect.cls("org.scalajs.linker.interface.OutputDirectory")
        val loggerCls = reflect.cls("org.scalajs.logging.Logger")
        val levelCls = reflect.cls("org.scalajs.logging.Level")
        val warnLevel = reflect.module("org.scalajs.logging.Level$Warn$")
        val logger = reflect.cls("org.scalajs.logging.ScalaConsoleLogger").getConstructor(levelCls).newInstance(warnLevel)

        val linkMethod = linker.getClass.getMethod("link", seqCls, seqCls, outDirCls, loggerCls, ecCls)
        val reportFuture = linkMethod.invoke(linker, irFiles, reflect.scalaList(initializers), outDirObj, logger, ec)
        val report = reflect.awaitInf(reportFuture)

        // Extract main JS file from report.publicModules
        val publicModules = reflect.iterableToSeq(report.getClass.getMethod("publicModules").invoke(report))
        val jsFileName = publicModules.headOption
          .map(m => m.getClass.getMethod("jsFileName").invoke(m).asInstanceOf[String])
          .getOrElse("main.js")
        val jsFile = outputDir.resolve(jsFileName)

        // Ensure Node.js knows ES modules are ESM when running main.js.
        val pkgJson = outputDir.resolve("package.json")
        if params.moduleKind == "esmodule" then Files.writeString(pkgJson, "{\"type\": \"module\"}\n")
        else Files.deleteIfExists(pkgJson)

        emit(Event.Log(id, params.target, "info", s"linked ${jsFile.getFileName} in ${elapsed}ms"))
        LinkJsResult(CompileStatus.Ok, elapsed, Some(jsFile.toString))
      }
    catch
      case e: VirtualMachineError => throw e
      case e: Throwable =>
        val root = Reflect.unwrap(e)
        if isBrokenLoader(root) then loaders.evict(linkerPaths)
        root.printStackTrace()
        val msg = Option(root.getMessage).filter(_.nonEmpty).getOrElse(root.toString)
        LinkJsResult(CompileStatus.Failed, elapsed, message = Some(msg))

  def linkNative(id: Long, params: LinkNativeParams, cancelled: AtomicBoolean, emit: Event => Unit): LinkNativeResult =
    val startNanos = System.nanoTime()
    def elapsed = (System.nanoTime() - startNanos).nanos.toMillis
    if cancelled.get then return LinkNativeResult(CompileStatus.Cancelled, elapsed)
    val toolsPaths = params.toolsClasspath.map(Path.of(_))
    try
      loaders.use(toolsPaths) { loader =>
        val reflect = Reflect(loader)
        val outputDir = Path.of(params.outputDir)
        Files.createDirectories(outputDir)

        val seqCls = reflect.cls("scala.collection.immutable.Seq")
        val optionCls = reflect.cls("scala.Option")

        // NativeConfig.empty
        val nativeConfigCls = reflect.cls("scala.scalanative.build.NativeConfig")
        var nativeConfig: AnyRef = nativeConfigCls.getMethod("empty").invoke(null)
        nativeConfig = nativeConfigCls.getMethod("withClang", classOf[Path]).invoke(nativeConfig, Path.of(params.clang))
        nativeConfig = nativeConfigCls.getMethod("withClangPP", classOf[Path]).invoke(nativeConfig, Path.of(params.clangPP))

        val modeCls = reflect.cls("scala.scalanative.build.Mode")
        val mode = modeCls.getMethod("apply", classOf[String]).invoke(null, params.mode)
        nativeConfig = nativeConfigCls.getMethod("withMode", modeCls).invoke(nativeConfig, mode)

        val gcCls = reflect.cls("scala.scalanative.build.GC")
        val gc = gcCls.getMethod("apply", classOf[String]).invoke(null, params.gc)
        nativeConfig = nativeConfigCls.getMethod("withGC", gcCls).invoke(nativeConfig, gc)

        val ltoCls = reflect.cls("scala.scalanative.build.LTO")
        val lto = ltoCls.getMethod("apply", classOf[String]).invoke(null, params.lto)
        nativeConfig = nativeConfigCls.getMethod("withLTO", ltoCls).invoke(nativeConfig, lto)

        nativeConfig = nativeConfigCls.getMethod("withBaseName", classOf[String]).invoke(nativeConfig, params.baseName)

        if params.compileOptions.nonEmpty then
          val existing = reflect.iterableToSeq(nativeConfigCls.getMethod("compileOptions").invoke(nativeConfig))
          nativeConfig = nativeConfigCls
            .getMethod("withCompileOptions", seqCls)
            .invoke(nativeConfig, reflect.scalaList(existing ++ params.compileOptions))
        if params.linkingOptions.nonEmpty then
          val existing = reflect.iterableToSeq(nativeConfigCls.getMethod("linkingOptions").invoke(nativeConfig))
          nativeConfig = nativeConfigCls
            .getMethod("withLinkingOptions", seqCls)
            .invoke(nativeConfig, reflect.scalaList(existing ++ params.linkingOptions))

        // Config.empty
        val configCls = reflect.cls("scala.scalanative.build.Config")
        var config: AnyRef = configCls.getMethod("empty").invoke(null)
        config = configCls.getMethod("withBaseDir", classOf[Path]).invoke(config, outputDir)
        config = configCls.getMethod("withModuleName", classOf[String]).invoke(config, params.moduleName)
        config = configCls.getMethod("withTestConfig", classOf[Boolean]).invoke(config, Boolean.box(params.test))

        val effectiveMain: Option[String] =
          if params.test then Some("scala.scalanative.testinterface.TestMain") else params.mainClass
        config = configCls.getMethod("withMainClass", optionCls).invoke(config, reflect.scalaOption(effectiveMain))

        val existingCp = params.classpath.map(Path.of(_)).filter(Files.exists(_))
        config = configCls.getMethod("withClassPath", seqCls).invoke(config, reflect.scalaList(existingCp))
        config = configCls.getMethod("withCompilerConfig", nativeConfigCls).invoke(config, nativeConfig)

        val loggerCls = reflect.cls("scala.scalanative.build.Logger")
        val logger = loggerCls.getMethod("default").invoke(null)
        config = configCls.getMethod("withLogger", loggerCls).invoke(config, logger)

        // Build.buildCachedAwait(config, scope)
        val scopeCls = reflect.cls("scala.scalanative.util.Scope")
        val scope = scopeCls.getMethod("unsafe").invoke(null)
        val binaryPath =
          try
            val buildCls = reflect.cls("scala.scalanative.build.Build")
            buildCls.getMethod("buildCachedAwait", configCls, scopeCls).invoke(null, config, scope).asInstanceOf[Path]
          finally
            val _ = scopeCls.getMethod("close").invoke(scope)

        emit(Event.Log(id, params.target, "info", s"linked ${binaryPath.getFileName} in ${elapsed}ms"))
        LinkNativeResult(CompileStatus.Ok, elapsed, Some(binaryPath.toString))
      }
    catch
      case e: VirtualMachineError => throw e
      case e: Throwable =>
        val root = Reflect.unwrap(e)
        if isBrokenLoader(root) then loaders.evict(toolsPaths)
        root.printStackTrace()
        val msg = Option(root.getMessage).filter(_.nonEmpty).getOrElse(root.toString)
        LinkNativeResult(CompileStatus.Failed, elapsed, message = Some(msg))

  private def isBrokenLoader(e: Throwable): Boolean =
    Iterator.iterate(e)(_.getCause).takeWhile(_ != null).exists {
      case _: LinkageError | _: ClassNotFoundException => true
      case _                                           => false
    }

private final class Reflect(loader: ClassLoader):
  def cls(name: String): Class[?] = Class.forName(name, true, loader)

  def module(name: String): AnyRef = cls(name).getField("MODULE$").get(null)

  def scalaList(items: Seq[AnyRef]): AnyRef =
    val consCls = cls("scala.collection.immutable.$colon$colon")
    val listCls = cls("scala.collection.immutable.List")
    val ctor = consCls.getConstructor(classOf[Object], listCls)
    items.foldRight(module("scala.collection.immutable.Nil$"))((head, tail) => ctor.newInstance(head, tail).asInstanceOf[AnyRef])

  def scalaOption(opt: Option[AnyRef]): AnyRef = opt match
    case None        => module("scala.None$")
    case Some(value) => cls("scala.Some").getConstructor(classOf[Object]).newInstance(value).asInstanceOf[AnyRef]

  def executionContextGlobal(): AnyRef =
    val impl = module("scala.concurrent.ExecutionContext$Implicits$")
    impl.getClass.getMethod("global").invoke(impl)

  def awaitInf(future: AnyRef): AnyRef =
    val durModule = module("scala.concurrent.duration.Duration$")
    val inf = durModule.getClass.getMethod("Inf").invoke(durModule)
    val awaitableCls = cls("scala.concurrent.Awaitable")
    val durationCls = cls("scala.concurrent.duration.Duration")
    cls("scala.concurrent.Await").getMethod("result", awaitableCls, durationCls).invoke(null, future, inf)

  def iterableToSeq(iterable: AnyRef): Seq[AnyRef] =
    val it = iterable.getClass.getMethod("iterator").invoke(iterable)
    val hasNext = it.getClass.getMethod("hasNext")
    val next = it.getClass.getMethod("next")
    val buf = Vector.newBuilder[AnyRef]
    while hasNext.invoke(it).asInstanceOf[Boolean] do buf += next.invoke(it)
    buf.result()

private object Reflect:
  @tailrec
  def unwrap(t: Throwable): Throwable = t match
    case e: InvocationTargetException if e.getCause != null => unwrap(e.getCause)
    case other                                              => other
