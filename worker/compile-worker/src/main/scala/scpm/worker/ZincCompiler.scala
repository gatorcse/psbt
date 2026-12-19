package scpm.worker

import sbt.internal.inc.*
import sbt.internal.inc.javac.JavaTools
import sbt.io.IO
import xsbti.compile.{
  APIChange,
  AnalysisContents,
  CompileOrder,
  CompileProgress,
  DefaultExternalHooks,
  IncOptions,
  InvalidationProfiler,
  RunProfiler,
  AuxiliaryClassFiles,
  ClassFileManager as XClassFileManager,
  TastyFiles
}
import xsbti.{ VirtualFile, VirtualFileRef }

import java.nio.file.{ Files, LinkOption, Path }
import java.util.Optional
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.locks.ReentrantLock
import java.util.concurrent.{ ConcurrentHashMap, TimeUnit }
import java.util.function.Supplier
import scala.annotation.tailrec
import scala.concurrent.duration.*

/** Compiles one `compile` request. */
trait CompileService:
  def compile(id: Long, params: CompileParams, cancelled: AtomicBoolean, emit: Event => Unit): CompileResult

/**
 * Runs Zinc incremental compilations. One instance serves all requests of the worker.
 * Fatal JVM errors ([[VirtualMachineError]]) propagate; everything else becomes a result.
 */
final class ZincCompiler(jdkFeatureOf: Option[String] => String = ZincCompiler.jdkFeature) extends CompileService:
  private val incremental = IncrementalCompilerImpl()
  private val scalaCompilers = ScalaCompilers()
  private val analyses = AnalysisCache()
  // Requests for the same analysis file (same target) must not overlap; different targets may.
  private val targetLocks = ConcurrentHashMap[Path, ReentrantLock]()

  def compile(id: Long, params: CompileParams, cancelled: AtomicBoolean, emit: Event => Unit): CompileResult =
    val startNanos = System.nanoTime()
    def result(status: CompileStatus, compiled: Int = 0, noop: Boolean = false, message: Option[String] = None) =
      CompileResult(status, (System.nanoTime() - startNanos).nanos.toMillis, compiled, noop, message)

    val analysisFile = Path.of(params.analysisFile)
    val lock = targetLocks.computeIfAbsent(Validation.canonical(analysisFile), _ => ReentrantLock())
    if !ZincCompiler.lockUnlessCancelled(lock, cancelled) then result(CompileStatus.Cancelled)
    else
      lazy val toolchain = Toolchain.of(params)
      try
        val compiledSources = CompiledSources()
        val (zincResult, kept) = scalaCompilers.use(toolchain) { scalac =>
          run(id, params, scalac, toolchain, analysisFile, cancelled, compiledSources, emit)
        }
        // The Scala 3 bridge stops a cancelled run without throwing; its class files were rolled
        // back and its partial analysis is discarded. A cancel that came after the class files were
        // kept is too late: the run finished, and its analysis must match its class files.
        if !kept then result(CompileStatus.Cancelled)
        else if !zincResult.hasModified then result(CompileStatus.Ok, noop = true)
        else
          val contents = AnalysisContents.create(zincResult.analysis, zincResult.setup)
          analyses.write(analysisFile, ZincCompiler.mapSourceRoot(contents, params.rootPaths, writing = true))
          result(CompileStatus.Ok, compiled = compiledSources.count)
      catch
        case _: xsbti.CompileCancelled               => result(CompileStatus.Cancelled)
        case _: xsbti.CompileFailed if cancelled.get => result(CompileStatus.Cancelled)
        case _: xsbti.CompileFailed                  => result(CompileStatus.Failed)
        // A stack overflow is the compiled code's problem; the worker stays healthy.
        case e: StackOverflowError =>
          e.printStackTrace()
          result(CompileStatus.Crashed, message = Some(e.toString))
        case e: VirtualMachineError => throw e
        case e: Throwable                            =>
          if ZincCompiler.isBrokenToolchain(e) then scalaCompilers.evict(toolchain)
          e.printStackTrace()
          result(CompileStatus.Crashed, message = Some(e.toString))
      finally lock.unlock()
    end if
  end compile

  private def run(
      id: Long,
      params: CompileParams,
      scalac: AnalyzingCompiler,
      toolchain: Toolchain,
      analysisFile: Path,
      cancelled: AtomicBoolean,
      compiledSources: CompiledSources,
      emit: Event => Unit
  ): (xsbti.compile.CompileResult, Boolean) =
    val jdk = jdkFeatureOf(params.javaHome)
    val converter = MappedFileConverter(params.rootPaths.map((k, v) => k -> Path.of(v)), allowMachinePath = true)
    def virtual(xs: Seq[String]): Array[VirtualFile] = xs.map(x => converter.toVirtualFile(Path.of(x))).toArray
    val logger = EventLogger(id, params.target, emit)

    val javaTools = JavaTools.directOrFork(
      scalac.scalaInstance,
      scalac.classpathOptions,
      params.javaHome.map(Path.of(_))
    )
    val reporter = DiagnosticReporter(
      id,
      params.target,
      path => converter.toPath(VirtualFileRef.of(path)).toString,
      emit
    )
    val classesDir = Path.of(params.classesDir)
    val previous = analyses.read(analysisFile).map(ZincCompiler.mapSourceRoot(_, params.rootPaths, writing = false))
    // Without an analysis nothing knows which class files are stale, so start from an empty
    // directory. The old one is moved aside, not deleted, until the run is known to be kept.
    val outputDir = ZincCompiler.movable(classesDir)
    val setAside = Option.when(previous.isEmpty && Files.exists(outputDir, LinkOption.NOFOLLOW_LINKS))(ZincCompiler.setAside(outputDir))
    var kept = false
    try
      Files.createDirectories(classesDir)
      // Scala 3 writes a .tasty file next to each class; they must go when their source does.
      val auxiliaryFiles: Array[AuxiliaryClassFiles] = if toolchain.isScala3 then Array(TastyFiles.instance) else Array()
      // Failed and cancelled runs restore the previous class files from this backup, on the same volume.
      val backup = Files.createTempDirectory(classesDir.toAbsolutePath.getParent, ".scpm-backup-")
      val classFiles = RollbackOnCancel(
        ClassFileManager.transactional(backup, auxiliaryFiles, sbt.util.Logger.xlog2Log(logger)),
        cancelled
      )
      val options = IncOptions
        .of()
        .withAuxiliaryClassFiles(auxiliaryFiles)
        .withExternalHooks(
          DefaultExternalHooks(Optional.of(ClassDirectoryHashing(converter, classesDir)), Optional.of(classFiles))
            .withInvalidationProfiler(compiledSources)
        )
      val setup = incremental.setup(
        lookup = UpstreamAnalyses(
          params.upstreamAnalyses.map(u => Path.of(u.classesDir) -> Path.of(u.analysisFile)).toMap,
          analyses,
          converter
        ),
        skip = false,
        cacheFile = analysisFile,
        cache = FreshCompilerCache(),
        incOptions = options,
        reporter = reporter,
        progress = Some(ProgressReporter(id, params.target, cancelled, emit)),
        earlyAnalysisStore = None,
        extra = Array(sbt.util.InterfaceUtil.t2("scpm.jdk" -> jdk))
      )
      val inputs = incremental.inputs(
        // The output directory comes first: an incremental run compiles only some sources, and
        // they see the rest through their class files.
        classpath = virtual(params.classesDir :: params.scalaLibraryClasspath ++ params.classpath),
        sources = virtual(params.sources),
        classesDirectory = classesDir,
        earlyJarPath = None,
        scalacOptions = params.scalacOptions.toArray,
        javacOptions = params.javacOptions.toArray,
        maxErrors = 100,
        sourcePositionMappers = Array.empty,
        order = CompileOrder.Mixed,
        compilers = ZincUtil.compilers(javaTools, scalac),
        setup = setup,
        pr = previous.fold(incremental.emptyPreviousResult)(incremental.previousResult),
        temporaryClassesDirectory = Optional.empty,
        converter = converter,
        stampReader = Stamps.timeWrapBinaryStamps(converter)
      )
      try
        val zincResult = incremental.compile(inputs, logger)
        // Zinc calls `complete` at the end of every run; this is the decision it made.
        kept = classFiles.kept.getOrElse(!cancelled.get)
        (zincResult, kept)
      finally IO.delete(backup.toFile)
    finally setAside.foreach(old => if kept then IO.delete(old.getParent.toFile) else ZincCompiler.restore(old, outputDir))
  end run

object ZincCompiler:
  // Zinc compares raw compiler options before checking source changes. Keep the workspace
  // source root portable in cached analysis, but always pass a real path to the compiler.
  private[worker] def mapSourceRoot(
      contents: AnalysisContents,
      roots: Map[String, String],
      writing: Boolean
  ): AnalysisContents =
    val setup = contents.getMiniSetup
    val options = setup.options
    val args = options.scalacOptions
    roots.get("WS") match
      case Some(root) if args.contains("-sourceroot") =>
        val marker = "${WS}"
        val (from, to) = if writing then (root, marker) else (marker, root)
        // Zinc compares the literal arguments. Path.relativize would discard "." components
        // and trailing separators, invalidating even a second build in the same workspace.
        def prefix(dir: String): String = dir.stripSuffix(java.io.File.separator) + java.io.File.separator
        val fromPrefix = prefix(from)
        val mapped = args.clone()
        for i <- 1 until args.length if args(i - 1) == "-sourceroot" do
          val path = args(i)
          if path == from then mapped(i) = to
          else if path.startsWith(fromPrefix) then mapped(i) = prefix(to) + path.stripPrefix(fromPrefix)
        AnalysisContents.create(contents.getAnalysis, setup.withOptions(options.withScalacOptions(mapped)))
      case _ => contents

  /** Feature/major version of the JDK compiling the target (`25` from `25.0.5`, `8` from `1.8.0`). */
  def jdkFeature(javaHome: Option[String]): String =
    javaHome
      .flatMap(h => parseReleaseFeature(Path.of(h).resolve("release")))
      .getOrElse(Runtime.version().feature().toString)

  private def parseReleaseFeature(releaseFile: Path): Option[String] =
    if !Files.isRegularFile(releaseFile) then None
    else
      val lines = Files.readAllLines(releaseFile)
      import scala.jdk.CollectionConverters.*
      lines.asScala.collectFirst {
        case l if l.trim.startsWith("JAVA_VERSION=") =>
          val raw = l.trim.stripPrefix("JAVA_VERSION=").trim.stripPrefix("\"").stripSuffix("\"").trim
          raw.split("[.\\-+]").toList match
            case "1" :: minor :: _ if minor.nonEmpty && minor.forall(_.isDigit) => minor
            case major :: _ if major.nonEmpty && major.forall(_.isDigit)        => major
            case _                                                              => ""
      }.filter(_.nonEmpty)

  /** Waits for the target's lock, giving up as soon as the request is cancelled. */
  @tailrec
  private def lockUnlessCancelled(lock: ReentrantLock, cancelled: AtomicBoolean): Boolean =
    if cancelled.get then false
    else if lock.tryLock(50, TimeUnit.MILLISECONDS) then
      val proceed = !cancelled.get
      if !proceed then lock.unlock()
      proceed
    else lockUnlessCancelled(lock, cancelled)

  /**
   * `dir` without a trailing `.` or `..`, which have no parent or name to move by. `x/.` is `x`
   * itself (a link stays a link); `x/..` is resolved on disk.
   */
  private def movable(dir: Path): Path =
    Option(dir.getFileName).map(_.toString) match
      case Some(".")  => movable(dir.getParent)
      case Some("..") => if Files.exists(dir) then dir.toRealPath() else dir.normalize
      case _          => dir

  /**
   * Moves `dir` into a new sibling directory (a rename on the same volume, so it either happens
   * or throws) and returns its new path.
   */
  private def setAside(dir: Path): Path =
    val aside = Files.createTempDirectory(dir.toAbsolutePath.getParent, ".scpm-clean-")
    Files.move(dir, aside.resolve(dir.getFileName))

  /** Puts a directory moved by [[setAside]] back in place of whatever is at `dir` now. */
  private def restore(old: Path, dir: Path): Unit =
    IO.delete(dir.toFile)
    Files.move(old, dir)
    IO.delete(old.getParent.toFile)

  /** Missing or incompatible classes mean the toolchain's jars are wrong; don't keep its loaders. */
  private def isBrokenToolchain(e: Throwable): Boolean =
    Iterator.iterate(e)(_.getCause).takeWhile(_ != null).exists {
      case _: LinkageError | _: ClassNotFoundException => true
      case _                                           => false
    }

/**
 * Zinc's transactional class-file manager, except that a cancelled run is rolled back even when
 * the compiler reports success: the Scala 3 bridge stops a cancelled run without failing it.
 */
private final class RollbackOnCancel(underlying: XClassFileManager, cancelled: AtomicBoolean)
    extends XClassFileManager:
  override def delete(classes: Array[VirtualFile]): Unit = underlying.delete(classes)
  override def generated(classes: Array[VirtualFile]): Unit = underlying.generated(classes)
  @deprecated("Zinc calls the VirtualFile variants", "2.1.0")
  def delete(classes: Array[java.io.File]): Unit = underlying.delete(classes)
  @deprecated("Zinc calls the VirtualFile variants", "2.1.0")
  def generated(classes: Array[java.io.File]): Unit = underlying.generated(classes)
  @volatile private var decision: Option[Boolean] = None

  /** Whether the run's class files were kept, once Zinc has completed the run. */
  def kept: Option[Boolean] = decision

  def complete(success: Boolean): Unit =
    val keep = success && !cancelled.get
    decision = Some(keep)
    underlying.complete(keep)

/** Counts the sources Zinc (re)compiles in a run, across all incremental cycles. */
private final class CompiledSources extends InvalidationProfiler:
  private val sources = ConcurrentHashMap.newKeySet[String]()

  def count: Int = sources.size

  def profileRun(): RunProfiler = new RunProfiler.DelegatingRunProfiler:
    def profiler(): RunProfiler = RunProfiler.EMPTY.INSTANCE
    override def registerCycle(
        invalidatedClasses: Array[String],
        invalidatedPackageObjects: Array[String],
        initialSources: Array[VirtualFileRef],
        invalidatedSources: Array[VirtualFileRef],
        recompiledClasses: Array[String],
        changesAfterRecompilation: Array[APIChange],
        nextInvalidations: Array[String],
        shouldCompileIncrementally: Boolean
    ): Unit = invalidatedSources.foreach(s => sources.add(s.id))

/** Emits `compile.progress` (at most every 100 ms, plus on every phase change) and polls for cancellation. */
private final class ProgressReporter(id: Long, target: String, cancelled: AtomicBoolean, emit: Event => Unit)
    extends CompileProgress:
  private val interval = 100.millis.toNanos
  private var lastPhase = ""
  private var lastEmit = 0L

  override def advance(current: Int, total: Int, prevPhase: String, nextPhase: String): Boolean =
    synchronized {
      val now = System.nanoTime()
      if nextPhase != lastPhase || now - lastEmit >= interval then
        lastPhase = nextPhase
        lastEmit = now
        emit(Event.Progress(id, target, nextPhase, current, total))
    }
    !cancelled.get

/** Forwards Zinc's own log messages (info and above) as `log` events. */
private final class EventLogger(id: Long, target: String, emit: Event => Unit) extends xsbti.Logger:
  private def log(level: String, msg: Supplier[String]) = emit(Event.Log(id, target, level, msg.get))
  def error(msg: Supplier[String]): Unit = log("error", msg)
  def warn(msg: Supplier[String]): Unit = log("warn", msg)
  def info(msg: Supplier[String]): Unit = log("info", msg)
  def debug(msg: Supplier[String]): Unit = ()
  def trace(exception: Supplier[Throwable]): Unit = exception.get.printStackTrace()
