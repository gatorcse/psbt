package scpm.worker

import java.io.IOException
import java.lang.reflect.InvocationTargetException
import java.net.URLClassLoader
import java.nio.file.attribute.BasicFileAttributes
import java.nio.file.{ FileVisitResult, Files, NoSuchFileException, Path, SimpleFileVisitor }
import java.util.concurrent.{
  CompletionException,
  ExecutionException,
  ExecutorService,
  ForkJoinPool,
  ForkJoinWorkerThread,
  TimeUnit,
  TimeoutException
}
import java.util.concurrent.atomic.{ AtomicBoolean, AtomicInteger, AtomicReference }
import scala.annotation.tailrec
import scala.concurrent.duration.*
import scala.jdk.CollectionConverters.*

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
        val outputDir = Path.of(params.outputDir).toAbsolutePath.normalize
        val stageDir = Linkers.createStageDir(outputDir)
        val fatalError = AtomicReference[Throwable]()
        val pool = Linkers.newLinkerPool(s"linkJs-$id", fatalError)
        val onCancel = () => { val _ = pool.shutdownNow() }
        try
          val linked = Linkers.runCancellable(s"linkJs-job-$id", cancelled, onCancel) {
            Linkers.checkCancelled(cancelled)

            // StandardConfig()
            val stdConfigCls = reflect.cls("org.scalajs.linker.interface.StandardConfig")
            var config: AnyRef = reflect.invokeCompanion("org.scalajs.linker.interface.StandardConfig", "apply")

            val moduleKindCls = reflect.cls("org.scalajs.linker.interface.ModuleKind")
            val moduleKind = params.moduleKind match
              case "commonjs" => reflect.module("org.scalajs.linker.interface.ModuleKind$CommonJSModule$")
              case "esmodule" => reflect.module("org.scalajs.linker.interface.ModuleKind$ESModule$")
              case _          => reflect.module("org.scalajs.linker.interface.ModuleKind$NoModule$")
            config = stdConfigCls.getMethod("withModuleKind", moduleKindCls).invoke(config, moduleKind)
            config = stdConfigCls.getMethod("withOptimizer", classOf[Boolean]).invoke(config, Boolean.box(params.optimize))
            val withMinify =
              try Some(stdConfigCls.getMethod("withMinify", classOf[Boolean]))
              catch case _: NoSuchMethodException => None
            withMinify.foreach(m => config = m.invoke(config, Boolean.box(params.optimize)))
            config = stdConfigCls.getMethod("withClosureCompilerIfAvailable", classOf[Boolean]).invoke(config, Boolean.box(false))
            config = stdConfigCls.getMethod("withSourceMap", classOf[Boolean]).invoke(config, Boolean.box(true))

            // ModuleInitializers
            val initClassName = "org.scalajs.linker.interface.ModuleInitializer"
            val initializers: Seq[AnyRef] =
              if params.test then
                val tai = reflect.module("org.scalajs.testing.adapter.TestAdapterInitializer$")
                val modName = tai.getClass.getMethod("ModuleClassName").invoke(tai).asInstanceOf[String]
                val mainName = tai.getClass.getMethod("MainMethodName").invoke(tai).asInstanceOf[String]
                Seq(
                  reflect.invokeCompanion(
                    initClassName,
                    "mainMethod",
                    Array(classOf[String], classOf[String]),
                    modName,
                    mainName
                  )
                )
              else
                params.mainClass match
                  case Some(mc) if params.args.isEmpty =>
                    Seq(
                      reflect.invokeCompanion(
                        initClassName,
                        "mainMethodWithArgs",
                        Array(classOf[String], classOf[String]),
                        mc,
                        "main"
                      )
                    )
                  case Some(mc) =>
                    val scalaListCls = reflect.cls("scala.collection.immutable.List")
                    val scalaArgs = reflect.scalaList(params.args)
                    Seq(
                      reflect.invokeCompanion(
                        initClassName,
                        "mainMethodWithArgs",
                        Array(classOf[String], classOf[String], scalaListCls),
                        mc,
                        "main",
                        scalaArgs
                      )
                    )
                  case None => Seq.empty

            val ec = reflect.fromExecutorService(pool)
            val ecCls = reflect.cls("scala.concurrent.ExecutionContext")
            val seqCls = reflect.cls("scala.collection.immutable.Seq")

            Linkers.checkCancelled(cancelled)

            // PathIRContainer.fromClasspath(classpath, ec)
            val existingCp = params.classpath.map(Path.of(_)).filter(Files.exists(_))
            val containersFuture = reflect.invokeCompanion(
              "org.scalajs.linker.PathIRContainer",
              "fromClasspath",
              Array(seqCls, ecCls),
              reflect.scalaList(existingCp),
              ec
            )
            val containersTuple = reflect.awaitCancellable(containersFuture, cancelled, onCancel, fatalError)
            val containers = containersTuple.getClass.getMethod("_1").invoke(containersTuple)

            Linkers.checkCancelled(cancelled)

            // StandardImpl.irFileCache().newCache.cached(containers, ec)
            val irCache = reflect.invokeCompanion("org.scalajs.linker.StandardImpl", "irFileCache")
            val cache = irCache.getClass.getMethod("newCache").invoke(irCache)
            val irFiles =
              try
                val irFuture = cache.getClass.getMethod("cached", seqCls, ecCls).invoke(cache, containers, ec)
                reflect.awaitCancellable(irFuture, cancelled, onCancel, fatalError)
              finally
                val _ = cache.getClass.getMethod("free").invoke(cache)

            Linkers.checkCancelled(cancelled)

            // StandardImpl.linker(config).link(irFiles, initializers, PathOutputDirectory(stageDir), logger, ec)
            val linker = reflect.invokeCompanion("org.scalajs.linker.StandardImpl", "linker", Array(stdConfigCls), config)
            val outDirObj =
              reflect.invokeCompanion("org.scalajs.linker.PathOutputDirectory", "apply", Array(classOf[Path]), stageDir)
            val outDirCls = reflect.cls("org.scalajs.linker.interface.OutputDirectory")
            val loggerCls = reflect.cls("org.scalajs.logging.Logger")
            val levelCls = reflect.cls("org.scalajs.logging.Level")
            val warnLevel = reflect.module("org.scalajs.logging.Level$Warn$")
            val logger = reflect.cls("org.scalajs.logging.ScalaConsoleLogger").getConstructor(levelCls).newInstance(warnLevel)

            val linkMethod = linker.getClass.getMethod("link", seqCls, seqCls, outDirCls, loggerCls, ecCls)
            val reportFuture = linkMethod.invoke(linker, irFiles, reflect.scalaList(initializers), outDirObj, logger, ec)
            val report = reflect.awaitCancellable(reportFuture, cancelled, onCancel, fatalError)

            Linkers.checkCancelled(cancelled)

            // Select the public module matching the initializer's module ID (or the emitted module
            // for export-only libraries), failing explicitly if no matching module was emitted.
            val publicModules = reflect.iterableToSeq(report.getClass.getMethod("publicModules").invoke(report))
            val requestedModuleId =
              initializers.headOption.map(i => i.getClass.getMethod("moduleID").invoke(i).asInstanceOf[String])
            def moduleIdOf(m: AnyRef): String = m.getClass.getMethod("moduleID").invoke(m).asInstanceOf[String]
            def jsFileNameOf(m: AnyRef): String = m.getClass.getMethod("jsFileName").invoke(m).asInstanceOf[String]

            val selectedModule: Either[String, String] = requestedModuleId match
              case Some(reqId) =>
                publicModules
                  .find(m => moduleIdOf(m) == reqId)
                  .map(jsFileNameOf)
                  .toRight(
                    if publicModules.isEmpty then
                      s"Scala.js linker emitted no public modules (expected module '$reqId')"
                    else
                      val emitted = publicModules.map(moduleIdOf).mkString(", ")
                      s"Scala.js linker did not emit expected public module '$reqId' (emitted: $emitted)"
                  )
              case None =>
                publicModules
                  .find(m => moduleIdOf(m) == "main")
                  .orElse(publicModules.headOption)
                  .map(jsFileNameOf)
                  .toRight(
                    "Scala.js linker emitted no public modules; set `mainClass` or add `@JSExportTopLevel` exports"
                  )

            selectedModule.map { jsFileName =>
              // Ensure Node.js knows ES modules are ESM when running the emitted JS file.
              val pkgJson = stageDir.resolve("package.json")
              if params.moduleKind == "esmodule" then Files.writeString(pkgJson, "{\"type\": \"module\"}\n")
              jsFileName
            }
          }

          Linkers.checkCancelled(cancelled)

          linked match
            case Left(errMsg) =>
              LinkJsResult(CompileStatus.Failed, elapsed, message = Some(errMsg))
            case Right(jsFileName) =>
              Linkers.checkCancelled(cancelled)
              Linkers.publishStageDir(stageDir, outputDir)
              val jsFile = outputDir.resolve(jsFileName)
              emit(Event.Log(id, params.target, "info", s"linked ${jsFile.getFileName} in ${elapsed}ms"))
              LinkJsResult(CompileStatus.Ok, elapsed, Some(jsFile.toString))
        finally
          if cancelled.get || fatalError.get != null then
            val _ = pool.shutdownNow()
            try
              val _ = pool.awaitTermination(250L, TimeUnit.MILLISECONDS)
            catch case _: InterruptedException => ()
          else pool.shutdown()
          if Files.exists(stageDir) then Linkers.deleteRecursively(stageDir)
      }
    catch
      case _: LinkCancelledException => LinkJsResult(CompileStatus.Cancelled, elapsed)
      case e: VirtualMachineError    => throw e
      case e: Throwable =>
        val root = Reflect.unwrap(e)
        root match
          case vme: VirtualMachineError => throw vme
          case _                        => ()
        if cancelled.get then LinkJsResult(CompileStatus.Cancelled, elapsed)
        else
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
        val outputDir = Path.of(params.outputDir).toAbsolutePath.normalize
        val stageDir = Linkers.createStageDir(outputDir)
        val fatalError = AtomicReference[Throwable]()
        val pool = Linkers.newLinkerPool(s"linkNative-$id", fatalError)
        val onCancel = () =>
          val _ = pool.shutdownNow()
          Linkers.terminateChildProcesses(stageDir)
        try
          val binaryPath = Linkers.runCancellable(s"linkNative-job-$id", cancelled, onCancel) {
            try
              Linkers.checkCancelled(cancelled)

              val seqCls = reflect.cls("scala.collection.immutable.Seq")
              val optionCls = reflect.cls("scala.Option")

              // NativeConfig.empty
              val nativeConfigCls = reflect.cls("scala.scalanative.build.NativeConfig")
              var nativeConfig: AnyRef = reflect.invokeCompanion("scala.scalanative.build.NativeConfig", "empty")
              nativeConfig = nativeConfigCls.getMethod("withClang", classOf[Path]).invoke(nativeConfig, Path.of(params.clang))
              nativeConfig = nativeConfigCls.getMethod("withClangPP", classOf[Path]).invoke(nativeConfig, Path.of(params.clangPP))

              val modeCls = reflect.cls("scala.scalanative.build.Mode")
              val mode = reflect.invokeCompanion("scala.scalanative.build.Mode", "apply", Array(classOf[String]), params.mode)
              nativeConfig = nativeConfigCls.getMethod("withMode", modeCls).invoke(nativeConfig, mode)

              val gcCls = reflect.cls("scala.scalanative.build.GC")
              val gc = reflect.invokeCompanion("scala.scalanative.build.GC", "apply", Array(classOf[String]), params.gc)
              nativeConfig = nativeConfigCls.getMethod("withGC", gcCls).invoke(nativeConfig, gc)

              val ltoCls = reflect.cls("scala.scalanative.build.LTO")
              val lto = reflect.invokeCompanion("scala.scalanative.build.LTO", "apply", Array(classOf[String]), params.lto)
              nativeConfig = nativeConfigCls.getMethod("withLTO", ltoCls).invoke(nativeConfig, lto)

              val baseName = Linkers.safeNativeBaseName(params.baseName)
              nativeConfig = nativeConfigCls.getMethod("withBaseName", classOf[String]).invoke(nativeConfig, baseName)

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
              var config: AnyRef = reflect.invokeCompanion("scala.scalanative.build.Config", "empty")
              config = configCls.getMethod("withBaseDir", classOf[Path]).invoke(config, stageDir)
              config = configCls.getMethod("withModuleName", classOf[String]).invoke(config, params.moduleName)
              config = configCls.getMethod("withTestConfig", classOf[Boolean]).invoke(config, Boolean.box(params.test))

              val effectiveMain: Option[String] =
                if params.test then Some("scala.scalanative.testinterface.TestMain") else params.mainClass
              config = configCls.getMethod("withMainClass", optionCls).invoke(config, reflect.scalaOption(effectiveMain))

              val existingCp = params.classpath.map(Path.of(_)).filter(Files.exists(_))
              config = configCls.getMethod("withClassPath", seqCls).invoke(config, reflect.scalaList(existingCp))
              config = configCls.getMethod("withCompilerConfig", nativeConfigCls).invoke(config, nativeConfig)

              val loggerCls = reflect.cls("scala.scalanative.build.Logger")
              val logger = reflect.invokeCompanion("scala.scalanative.build.Logger", "default")
              config = configCls.getMethod("withLogger", loggerCls).invoke(config, logger)

              val ec = reflect.fromExecutorService(pool)
              val ecCls = reflect.cls("scala.concurrent.ExecutionContext")

              Linkers.checkCancelled(cancelled)

              // Build.buildCached(config, scope, ec)
              val scopeCls = reflect.cls("scala.scalanative.util.Scope")
              val scope = reflect.invokeCompanion("scala.scalanative.util.Scope", "unsafe")
              try
                val future = reflect.invokeCompanion(
                  "scala.scalanative.build.Build",
                  "buildCached",
                  Array(configCls, scopeCls, ecCls),
                  config,
                  scope,
                  ec
                )
                reflect.awaitCancellable(future, cancelled, onCancel, fatalError).asInstanceOf[Path]
              finally
                val _ = scopeCls.getMethod("close").invoke(scope)
            finally
              if cancelled.get then Linkers.terminateChildProcesses(stageDir)
          }

          Linkers.checkCancelled(cancelled)

          val realStage =
            try stageDir.toRealPath()
            catch case _: IOException => stageDir.toAbsolutePath.normalize
          val realBin =
            try binaryPath.toRealPath()
            catch case _: IOException => binaryPath.toAbsolutePath.normalize
          val relBinary =
            if realBin.startsWith(realStage) then realStage.relativize(realBin)
            else Path.of(binaryPath.getFileName.toString)

          Linkers.checkCancelled(cancelled)
          Linkers.publishStageDir(stageDir, outputDir)
          val finalBinary = outputDir.resolve(relBinary)
          emit(Event.Log(id, params.target, "info", s"linked ${finalBinary.getFileName} in ${elapsed}ms"))
          LinkNativeResult(CompileStatus.Ok, elapsed, Some(finalBinary.toString))
        finally
          if cancelled.get || fatalError.get != null then
            val _ = pool.shutdownNow()
            Linkers.terminateChildProcesses(stageDir)
            try
              val _ = pool.awaitTermination(250L, TimeUnit.MILLISECONDS)
            catch case _: InterruptedException => ()
          else pool.shutdown()
          if Files.exists(stageDir) then Linkers.deleteRecursively(stageDir)
      }
    catch
      case _: LinkCancelledException => LinkNativeResult(CompileStatus.Cancelled, elapsed)
      case e: VirtualMachineError    => throw e
      case e: Throwable =>
        val root = Reflect.unwrap(e)
        root match
          case vme: VirtualMachineError => throw vme
          case _                        => ()
        if cancelled.get then LinkNativeResult(CompileStatus.Cancelled, elapsed)
        else
          if isBrokenLoader(root) then loaders.evict(toolsPaths)
          root.printStackTrace()
          val msg = Option(root.getMessage).filter(_.nonEmpty).getOrElse(root.toString)
          LinkNativeResult(CompileStatus.Failed, elapsed, message = Some(msg))

  private def isBrokenLoader(e: Throwable): Boolean =
    Iterator.iterate(e)(_.getCause).takeWhile(_ != null).exists {
      case _: LinkageError | _: ClassNotFoundException => true
      case _                                           => false
    }

private final class LinkCancelledException extends RuntimeException("link cancelled")

private object Linkers:
  private val StackSize = 64L * 1024 * 1024

  def safeNativeBaseName(baseName: String): String =
    if baseName.equalsIgnoreCase("native") then "native-app" else baseName

  def checkCancelled(cancelled: AtomicBoolean): Unit =
    if cancelled.get then throw LinkCancelledException()

  def newLinkerPool(name: String, fatalError: AtomicReference[Throwable]): ForkJoinPool =
    val counter = AtomicInteger(0)
    val ueh: Thread.UncaughtExceptionHandler = (_, t) =>
      val _ = fatalError.compareAndSet(null, t)
    val factory = new ForkJoinPool.ForkJoinWorkerThreadFactory:
      def newThread(pool: ForkJoinPool): ForkJoinWorkerThread =
        val t = ForkJoinPool.defaultForkJoinWorkerThreadFactory.newThread(pool)
        t.setName(s"$name-${counter.incrementAndGet()}")
        t.setDaemon(true)
        t.setUncaughtExceptionHandler(ueh)
        t
    new ForkJoinPool(math.max(2, Runtime.getRuntime.availableProcessors), factory, ueh, true):
      override def execute(task: Runnable): Unit =
        super.execute(() =>
          try task.run()
          catch
            case vme: VirtualMachineError =>
              val _ = fatalError.compareAndSet(null, vme)
              throw vme
        )

  def runCancellable[A](name: String, cancelled: AtomicBoolean, onCancel: () => Unit)(body: => A): A =
    if cancelled.get then
      onCancel()
      throw LinkCancelledException()
    val result = AtomicReference[Either[Throwable, A]]()
    val worker = Thread(
      null,
      () =>
        try result.set(Right(body))
        catch case t: Throwable => result.set(Left(t)),
      name,
      StackSize
    )
    worker.setDaemon(true)
    worker.start()

    def awaitWorkerExitAfterCancel(): Nothing =
      var interrupted = false
      while worker.isAlive do
        worker.interrupt()
        try onCancel()
        catch case _: Throwable => ()
        try worker.join(50L)
        catch case _: InterruptedException => interrupted = true
      if interrupted then Thread.currentThread.interrupt()
      result.get() match
        case Left(vme: VirtualMachineError) => throw vme
        case _                              => throw LinkCancelledException()

    while worker.isAlive do
      if cancelled.get then awaitWorkerExitAfterCancel()
      try worker.join(50L)
      catch
        case _: InterruptedException =>
          cancelled.set(true)
          awaitWorkerExitAfterCancel()
    if cancelled.get then
      try onCancel()
      catch case _: Throwable => ()
      result.get() match
        case Left(vme: VirtualMachineError) => throw vme
        case _                              => throw LinkCancelledException()
    result.get() match
      case Right(v)  => v
      case Left(err) => throw err
      case null      => throw LinkCancelledException()

  def createStageDir(outputDir: Path): Path =
    val parent = Option(outputDir.getParent).getOrElse(Path.of(".").toAbsolutePath.normalize)
    Files.createDirectories(parent)
    Files.createTempDirectory(parent, s".${outputDir.getFileName}.stage-")

  def publishStageDir(stageDir: Path, outputDir: Path): Unit =
    val parent = Option(outputDir.getParent).getOrElse(Path.of(".").toAbsolutePath.normalize)
    Files.createDirectories(parent)
    var backup: Option[Path] = None
    try
      if Files.exists(outputDir) then
        val tmp = Files.createTempDirectory(parent, s".${outputDir.getFileName}.old-")
        Files.deleteIfExists(tmp)
        Files.move(outputDir, tmp)
        backup = Some(tmp)
      Files.move(stageDir, outputDir)
      backup.foreach(deleteRecursively)
      backup = None
    catch
      case e: Throwable =>
        if !Files.exists(outputDir) then
          backup.foreach { b =>
            if Files.exists(b) then
              try
                val _ = Files.move(b, outputDir)
              catch case _: Throwable => ()
          }
        throw e

  def deleteRecursively(dir: Path): Unit =
    if !Files.exists(dir) then return
    try
      Files.walkFileTree(
        dir,
        new SimpleFileVisitor[Path]:
          override def visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult =
            Files.deleteIfExists(file)
            FileVisitResult.CONTINUE
          override def postVisitDirectory(d: Path, exc: IOException): FileVisitResult =
            Files.deleteIfExists(d)
            FileVisitResult.CONTINUE
      )
    catch case _: NoSuchFileException | _: IOException => ()

  def terminateChildProcesses(stageDir: Path): Unit =
    val dirName = stageDir.getFileName.toString
    val fullPath = stageDir.toAbsolutePath.normalize.toString
    val matching = ProcessHandle.current.descendants.iterator.asScala.filter { ph =>
      val info = ph.info
      val cmdMatch =
        info.commandLine.isPresent && (info.commandLine.get.contains(dirName) || info.commandLine.get.contains(fullPath))
      val argsMatch =
        info.arguments.isPresent && info.arguments.get.exists(a => a.contains(dirName) || a.contains(fullPath))
      cmdMatch || argsMatch
    }.toList
    matching.foreach(_.destroy())
    matching.foreach { ph =>
      if ph.isAlive then
        try
          val _ = ph.onExit.get(100L, TimeUnit.MILLISECONDS)
        catch case _: Throwable => ()
        if ph.isAlive then ph.destroyForcibly()
    }

private final class Reflect(loader: ClassLoader):
  def cls(name: String): Class[?] = Class.forName(name, true, loader)

  def module(name: String): AnyRef = cls(name).getField("MODULE$").get(null)

  def invokeCompanion(
      className: String,
      methodName: String,
      paramTypes: Array[Class[?]] = Array.empty,
      args: AnyRef*
  ): AnyRef =
    try
      val companion = module(className + "$")
      companion.getClass.getMethod(methodName, paramTypes*).invoke(companion, args*)
    catch
      case _: ClassNotFoundException | _: NoSuchFieldException | _: NoSuchMethodException =>
        cls(className).getMethod(methodName, paramTypes*).invoke(null, args*)

  def scalaList(items: Seq[AnyRef]): AnyRef =
    val consCls = cls("scala.collection.immutable.$colon$colon")
    val listCls = cls("scala.collection.immutable.List")
    val ctor = consCls.getConstructor(classOf[Object], listCls)
    items.foldRight(module("scala.collection.immutable.Nil$"))((head, tail) => ctor.newInstance(head, tail).asInstanceOf[AnyRef])

  def scalaOption(opt: Option[AnyRef]): AnyRef = opt match
    case None        => module("scala.None$")
    case Some(value) => cls("scala.Some").getConstructor(classOf[Object]).newInstance(value).asInstanceOf[AnyRef]

  def fromExecutorService(executor: ExecutorService): AnyRef =
    val ecModule = module("scala.concurrent.ExecutionContext$")
    ecModule.getClass.getMethod("fromExecutorService", classOf[ExecutorService]).invoke(ecModule, executor)

  def awaitCancellable(
      future: AnyRef,
      cancelled: AtomicBoolean,
      onCancel: () => Unit,
      fatalError: AtomicReference[Throwable]
  ): AnyRef =
    val durModule = module("scala.concurrent.duration.Duration$")
    val step =
      durModule.getClass
        .getMethod("apply", classOf[Long], classOf[TimeUnit])
        .invoke(durModule, Long.box(50L), TimeUnit.MILLISECONDS)
    val awaitModule = module("scala.concurrent.Await$")
    val awaitableCls = cls("scala.concurrent.Awaitable")
    val durationCls = cls("scala.concurrent.duration.Duration")
    val resultMethod = awaitModule.getClass.getMethod("result", awaitableCls, durationCls)

    def checkFatal(): Unit =
      Option(fatalError.get).foreach {
        case vme: VirtualMachineError =>
          try onCancel()
          catch case _: Throwable => ()
          throw vme
        case err if !cancelled.get =>
          try onCancel()
          catch case _: Throwable => ()
          throw err
        case _ => ()
      }

    var done = false
    var value: AnyRef = null
    while !done do
      checkFatal()
      if cancelled.get then
        onCancel()
        throw LinkCancelledException()
      try
        value = resultMethod.invoke(awaitModule, future, step)
        done = true
      catch
        case e: Throwable =>
          Reflect.unwrap(e) match
            case _: TimeoutException =>
              checkFatal()
              if cancelled.get then
                onCancel()
                throw LinkCancelledException()
            case ie: InterruptedException =>
              checkFatal()
              if cancelled.get then
                onCancel()
                throw LinkCancelledException()
              else throw ie
            case vme: VirtualMachineError => throw vme
            case other                    => throw other
    checkFatal()
    if cancelled.get then
      onCancel()
      throw LinkCancelledException()
    value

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
    case e: ExecutionException if e.getCause != null        => unwrap(e.getCause)
    case e: CompletionException if e.getCause != null       => unwrap(e.getCause)
    case other                                              => other
