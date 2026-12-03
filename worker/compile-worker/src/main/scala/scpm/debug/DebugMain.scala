package scpm.debug

import ch.epfl.scala.debugadapter.*
import ch.epfl.scala.debugadapter.testing.*
import com.github.plokhotnyuk.jsoniter_scala.core.*
import com.github.plokhotnyuk.jsoniter_scala.macros.*

import java.io.{BufferedReader, BufferedWriter, File, FileDescriptor, FileOutputStream, InputStreamReader, OutputStreamWriter, PrintStream}
import java.net.{InetSocketAddress, URLClassLoader}
import java.nio.charset.StandardCharsets.UTF_8
import java.nio.file.{Files, Path, Paths}
import java.util.concurrent.{ConcurrentHashMap, Executors, TimeUnit}
import java.util.concurrent.atomic.{AtomicBoolean, AtomicLong}
import scala.collection.concurrent.TrieMap
import scala.collection.mutable
import scala.concurrent.{Await, ExecutionContext, Future, Promise}
import scala.concurrent.duration.*
import scala.jdk.CollectionConverters.*
import scala.util.{Success, Try}

final case class TestRunSpec(
    target: String,
    testClassesDirs: List[String] = Nil,
    filters: List[String] = Nil,
    testNames: List[String] = Nil
)

final case class ModuleSpec(
    name: String,
    scalaVersion: Option[String] = None,
    scalacOptions: List[String] = Nil,
    classesDir: String,
    sourceDirs: List[String] = Nil
)

final case class LibrarySpec(
    artifactId: String,
    version: String,
    path: String,
    sourceJar: Option[String] = None
)

final case class DebugSpec(
    mode: String,
    name: String,
    scalaVersion: Option[String] = None,
    javaHome: Option[String] = None,
    javaBin: String,
    workingDirectory: String,
    env: Map[String, String] = Map.empty,
    jvmOptions: List[String] = Nil,
    mainClass: Option[String] = None,
    arguments: List[String] = Nil,
    testRunnerClasspath: List[String] = Nil,
    testRun: Option[TestRunSpec] = None,
    scalaCompilerClasspath: List[String] = Nil,
    modules: List[ModuleSpec] = Nil,
    libraries: List[LibrarySpec] = Nil,
    unmanagedEntries: List[String] = Nil
)

object DebugSpec:
  private val readerConfig: ReaderConfig = ReaderConfig.withAppendHexDumpToParseException(false)
  given JsonValueCodec[TestRunSpec] = JsonCodecMaker.make
  given JsonValueCodec[ModuleSpec] = JsonCodecMaker.make
  given JsonValueCodec[LibrarySpec] = JsonCodecMaker.make
  given JsonValueCodec[DebugSpec] = JsonCodecMaker.make

  def decode(line: String): DebugSpec = readFromString[DebugSpec](line, readerConfig)
  def encode(spec: DebugSpec): String = writeToString(spec)

final case class ListeningEvent(uri: String, event: String = "listening")
object ListeningEvent:
  given JsonValueCodec[ListeningEvent] = JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false))

final case class AdapterLogEvent(level: String, message: String, event: String = "log")
object AdapterLogEvent:
  given JsonValueCodec[AdapterLogEvent] = JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false))

final case class ResolveRequest(id: Long, deps: List[String], method: String = "resolve")
object ResolveRequest:
  given JsonValueCodec[ResolveRequest] = JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false))

final case class ResolveResponse(id: Long, jars: List[String] = Nil, error: Option[String] = None)
object ResolveResponse:
  given JsonValueCodec[ResolveResponse] = JsonCodecMaker.make

private final case class TestRunnerEnvelope(
    id: Option[Long] = None,
    method: Option[String] = None,
    params: Option[TestRunnerEvent] = None
)
private object TestRunnerEnvelope:
  given JsonValueCodec[TestRunnerFailure] = JsonCodecMaker.make
  given JsonValueCodec[TestRunnerEvent] = JsonCodecMaker.make
  given JsonValueCodec[TestRunnerEnvelope] = JsonCodecMaker.make

private[debug] final case class TestRunnerFailure(
    message: Option[String] = None,
    file: Option[String] = None,
    line: Option[Int] = None,
    stackTrace: Option[String] = None
)

private[debug] final case class TestRunnerEvent(
    t: String,
    suite: Option[String] = None,
    name: Option[String] = None,
    status: Option[String] = None,
    durationMs: Option[Long] = None,
    level: Option[String] = None,
    message: Option[String] = None,
    failure: Option[TestRunnerFailure] = None
)

private final case class TestRunnerRunParams(
    target: String,
    testClassesDirs: List[String],
    frameworks: List[String] = Nil,
    filters: List[String] = Nil,
    testNames: List[String] = Nil
)

private final case class TestRunnerRequest(id: Long, method: String, params: TestRunnerRunParams)
private object TestRunnerRequest:
  given JsonValueCodec[TestRunnerRunParams] = JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false).withTransientEmpty(false))
  given JsonValueCodec[TestRunnerRequest] = JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false))

object DebugMain:
  private val JdwpPrefix = "Listening for transport dt_socket at address:"
  private[debug] val readerConfig: ReaderConfig = ReaderConfig.withAppendHexDumpToParseException(false)

  def main(args: Array[String]): Unit =
    val protocolOut = new PrintStream(new FileOutputStream(FileDescriptor.out), true, UTF_8)
    // Redirect System.out to stderr before creating any debug adapter objects so stray prints
    // never corrupt the JSON-lines protocol channel on stdout.
    System.setOut(System.err)

    val outLock = new Object
    def sendLine(json: String): Unit =
      outLock.synchronized {
        protocolOut.println(json)
        protocolOut.flush()
      }

    val stdin = new BufferedReader(new InputStreamReader(System.in, UTF_8))
    val firstLine = stdin.readLine()
    if firstLine == null then
      sendLine(writeToString(AdapterLogEvent("error", "scpm debug adapter: missing spec on stdin")))
      System.exit(1)

    val spec =
      try DebugSpec.decode(firstLine)
      catch
        case e: Throwable =>
          sendLine(writeToString(AdapterLogEvent("error", s"scpm debug adapter: invalid spec: ${e.getMessage}")))
          System.exit(1)
          return

    val executor = Executors.newCachedThreadPool { r =>
      val t = new Thread(r, "scpm-debug-adapter")
      t.setDaemon(true)
      t
    }
    given ExecutionContext = ExecutionContext.fromExecutorService(executor)

    val pendingResolves = new ConcurrentHashMap[Long, Promise[Seq[Path]]]()
    val nextResolveId = new AtomicLong(1L)

    def resolveDeps(deps: List[String]): Try[Seq[Path]] =
      val id = nextResolveId.getAndIncrement()
      val promise = Promise[Seq[Path]]()
      pendingResolves.put(id, promise)
      try
        sendLine(writeToString(ResolveRequest(id, deps)))
        Try(Await.result(promise.future, 60.seconds))
      finally
        pendingResolves.remove(id)
        ()

    val logger = new Logger:
      override def debug(msg: => String): Unit = ()
      override def info(msg: => String): Unit = sendLine(writeToString(AdapterLogEvent("info", msg)))
      override def warn(msg: => String): Unit = sendLine(writeToString(AdapterLogEvent("warn", msg)))
      override def error(msg: => String): Unit = sendLine(writeToString(AdapterLogEvent("error", msg)))
      override def trace(t: => Throwable): Unit =
        sendLine(writeToString(AdapterLogEvent("error", s"${t.getClass.getName}: ${t.getMessage}")))

    val address = new DebugServer.Address()
    val localPort = address.serverSocket.getLocalPort
    val localUri = s"tcp://127.0.0.1:$localPort"
    val debuggee = new ScpmDebuggee(spec, logger)
    val toolsResolver = new ScpmToolsResolver(spec, resolveDeps)
    val server = DebugServer(debuggee, toolsResolver, logger, address, DebugConfig.default.copy(gracePeriod = 30.seconds))

    val stdinThread = new Thread(
      () => {
        try
          var line = stdin.readLine()
          while line != null do
            if line.nonEmpty then
              try
                val resp = readFromString[ResolveResponse](line, readerConfig)
                val p = pendingResolves.remove(resp.id)
                if p != null then
                  resp.error match
                    case Some(err) => p.tryFailure(new RuntimeException(err))
                    case None => p.trySuccess(resp.jars.map(Paths.get(_)))
              catch case _: Throwable => ()
            line = stdin.readLine()
        catch case _: Throwable => ()
        finally
          pendingResolves.forEach { (_, p) =>
            p.tryFailure(new RuntimeException("debug adapter stdin closed"))
            ()
          }
          server.close()
      },
      "scpm-debug-stdin"
    )
    stdinThread.setDaemon(true)
    stdinThread.start()

    try
      sendLine(writeToString(ListeningEvent(localUri)))
      val running = server.run()
      Await.result(running, Duration.Inf)
    finally
      server.close()
      executor.shutdownNow()
    System.exit(0)

  /** Parses the bound JDWP TCP port from a HotSpot `dt_socket` listening banner line. */
  def parseJdwpPort(line: String): Option[Int] =
    val idx = line.indexOf(JdwpPrefix)
    if idx < 0 then None
    else
      val addr = line.substring(idx + JdwpPrefix.length).trim
      val portPart = addr.lastIndexOf(':') match
        case -1 => addr
        case colon => addr.substring(colon + 1).trim
      portPart.toIntOption.filter(p => p > 0 && p <= 65535)

  private[debug] def toSingleTestSummary(event: TestRunnerEvent): SingleTestSummary =
    val name = event.name.getOrElse("")
    val duration = event.durationMs.getOrElse(0L)
    event.status.getOrElse("skipped") match
      case "passed" => SingleTestResult.Passed(name, duration)
      case "failed" | "error" =>
        val msg = event.failure.flatMap(_.message).getOrElse("")
        val formatted = TestSuiteEventHandler.formatError(name, msg, indentSize = 0)
        val stack = event.failure.flatMap(_.stackTrace).getOrElse("")
        val loc = (for
          f <- event.failure.flatMap(_.file)
          l <- event.failure.flatMap(_.line)
          if l > 0
        yield new TestLocation(f, l)).orNull
        SingleTestResult.Failed(name, duration, formatted, stack, loc)
      case _ => SingleTestResult.Skipped(name)

private final class ScpmToolsResolver(
    spec: DebugSpec,
    resolveDeps: List[String] => Try[Seq[Path]]
) extends DebugToolsResolver:
  private val compilerCache = TrieMap[String, ClassLoader]()
  private val resolvedCache = TrieMap[List[String], Try[Seq[Path]]]()

  private def resolveCached(deps: List[String]): Try[Seq[Path]] =
    resolvedCache.getOrElseUpdate(deps, resolveDeps(deps))

  override def resolveExpressionCompiler(sv: ScalaVersion): Try[ClassLoader] =
    val key = sv.value
    compilerCache.get(key) match
      case Some(cl) => Success(cl)
      case None =>
        val pathsTry =
          if sv.isScala3 && sv.minor >= 7 && spec.scalaCompilerClasspath.nonEmpty && spec.scalaVersion.contains(sv.value) then
            Success(spec.scalaCompilerClasspath.map(Paths.get(_)))
          else if sv.isScala3 && sv.minor >= 7 then
            resolveCached(List(s"org.scala-lang:scala3-compiler_3:${sv.value}"))
          else
            resolveCached(List(s"${BuildInfo.organization}:${BuildInfo.expressionCompilerName}_${sv.value}:${BuildInfo.version}"))
        pathsTry.map { paths =>
          val urls = paths.map(_.toUri.toURL).toArray
          val cl = new URLClassLoader(urls, null)
          compilerCache.putIfAbsent(key, cl).getOrElse(cl)
        }

  override def resolveDecoder(sv: ScalaVersion): Try[Seq[Path]] =
    resolveCached(List(s"${BuildInfo.organization}:${BuildInfo.decoderName}_3:${BuildInfo.version}"))

private final class ScpmDebuggee(spec: DebugSpec, logger: Logger) extends Debuggee:
  override def name: String = spec.name

  override def scalaVersion: ScalaVersion =
    ScalaVersion(spec.scalaVersion.getOrElse("3.9.0"))

  override def modules: Seq[Module] =
    spec.modules.map { m =>
      Module(
        name = m.name,
        scalaVersion = m.scalaVersion.map(ScalaVersion.apply),
        scalacOptions = m.scalacOptions,
        absolutePath = Paths.get(m.classesDir),
        sourceEntries = m.sourceDirs.map(d => SourceDirectory(Paths.get(d)))
      )
    }

  override def libraries: Seq[Library] =
    spec.libraries.map { l =>
      Library(
        artifactId = l.artifactId,
        version = l.version,
        absolutePath = Paths.get(l.path),
        sourceEntries = l.sourceJar.map(j => SourceJar(Paths.get(j))).toSeq
      )
    }

  override def unmanagedEntries: Seq[UnmanagedEntry] =
    spec.unmanagedEntries.map(p => UnmanagedEntry(Paths.get(p)))

  override def javaRuntime: Option[JavaRuntime] =
    spec.javaHome.flatMap(JavaRuntime.apply)

  override def observeClassUpdates(onClassUpdate: Seq[String] => Unit): java.io.Closeable =
    () => ()

  override def run(listener: DebuggeeListener): CancelableFuture[Unit] =
    spec.mode match
      case "attach" =>
        val promise = Promise[Unit]()
        new CancelableFuture[Unit]:
          override def future: Future[Unit] = promise.future
          override def cancel(): Unit =
            promise.trySuccess(())
            ()
      case "main" =>
        launchJvm(listener, testMode = false)
      case "test" =>
        launchJvm(listener, testMode = true)
      case other =>
        val promise = Promise[Unit]()
        promise.tryFailure(new IllegalArgumentException(s"unsupported debug mode: $other"))
        new CancelableFuture[Unit]:
          override def future: Future[Unit] = promise.future
          override def cancel(): Unit = ()

  private def launchJvm(listener: DebuggeeListener, testMode: Boolean): CancelableFuture[Unit] =
    val promise = Promise[Unit]()
    val cancelled = new AtomicBoolean(false)
    val notifiedListening = new AtomicBoolean(false)
    val jdwpFlag = "-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0"

    val cpEntries =
      if testMode then spec.testRunnerClasspath ++ classPath.map(_.toString)
      else classPath.map(_.toString)
    val cpArg = cpEntries.mkString(File.pathSeparator)

    val mainAndArgs =
      if testMode then List("scpm.testrunner.Main")
      else spec.mainClass.toList ++ spec.arguments

    val cmd = (List(spec.javaBin, jdwpFlag) ++ spec.jvmOptions ++ List("-cp", cpArg) ++ mainAndArgs).asJava
    val pb = new ProcessBuilder(cmd)
    val workDir = new File(spec.workingDirectory)
    if workDir.isDirectory then pb.directory(workDir)
    else
      val root = Paths.get(spec.workingDirectory)
      if Files.isDirectory(root) then pb.directory(root.toFile)
    spec.env.foreach { case (k, v) => pb.environment().put(k, v) }

    val process =
      try pb.start()
      catch
        case e: Throwable =>
          promise.tryFailure(e)
          return new CancelableFuture[Unit]:
            override def future: Future[Unit] = promise.future
            override def cancel(): Unit = ()

    val testRunStarted = new AtomicBoolean(false)
    val stdinWriter = new BufferedWriter(new OutputStreamWriter(process.getOutputStream, UTF_8))

    def handleBanner(line: String): Boolean =
      DebugMain.parseJdwpPort(line) match
        case Some(port) =>
          if notifiedListening.compareAndSet(false, true) then
            listener.onListening(new InetSocketAddress("127.0.0.1", port))
          true
        case None => false

    if testMode then
      spec.testRun.foreach { tr =>
        if testRunStarted.compareAndSet(false, true) then
          val req = TestRunnerRequest(
            id = 1L,
            method = "run",
            params = TestRunnerRunParams(
              target = tr.target,
              testClassesDirs = tr.testClassesDirs,
              filters = tr.filters,
              testNames = tr.testNames
            )
          )
          try
            stdinWriter.write(writeToString(req))
            stdinWriter.newLine()
            stdinWriter.flush()
          catch case _: Throwable => ()
      }
    else
      try stdinWriter.close()
      catch case _: Throwable => ()

    val stdoutThread = new Thread(
      () => {
        val suiteEvents = mutable.LinkedHashMap[String, mutable.ListBuffer[SingleTestSummary]]()
        def flushSuite(suite: String, duration: Long): Unit =
          val tests = suiteEvents.remove(suite).map(_.toList).getOrElse(Nil)
          listener.testResult(TestSuiteSummary(suite, duration, tests.asJava))

        val reader = new BufferedReader(new InputStreamReader(process.getInputStream, UTF_8))
        try
          var line = reader.readLine()
          while line != null do
            if !handleBanner(line) then
              if testMode && line.startsWith("{") then
                try
                  val env = readFromString[TestRunnerEnvelope](line, DebugMain.readerConfig)
                  if env.id.contains(1L) then
                    try stdinWriter.close()
                    catch case _: Throwable => ()
                  else if env.method.contains("event") then
                    env.params.foreach { ev =>
                      ev.t match
                        case "log" =>
                          val msg = ev.message.getOrElse("")
                          if ev.level.contains("error") then listener.err(msg) else listener.out(msg)
                        case "test.suite.start" =>
                          ev.suite.foreach(s => suiteEvents.getOrElseUpdate(s, mutable.ListBuffer.empty))
                        case "test.case" =>
                          val suite = ev.suite.getOrElse("")
                          val buf = suiteEvents.getOrElseUpdate(suite, mutable.ListBuffer.empty)
                          buf += DebugMain.toSingleTestSummary(ev)
                        case "test.suite.end" =>
                          ev.suite.foreach(s => flushSuite(s, ev.durationMs.getOrElse(0L)))
                        case _ => ()
                    }
                catch case _: Throwable => listener.out(line)
              else listener.out(line)
            line = reader.readLine()
        catch case _: Throwable => ()
        finally
          if testMode && suiteEvents.nonEmpty then
            suiteEvents.keys.toList.foreach(s => flushSuite(s, 0L))
          try reader.close()
          catch case _: Throwable => ()
      },
      "scpm-debuggee-stdout"
    )
    stdoutThread.setDaemon(true)
    stdoutThread.start()

    val stderrThread = new Thread(
      () => {
        val reader = new BufferedReader(new InputStreamReader(process.getErrorStream, UTF_8))
        try
          var line = reader.readLine()
          while line != null do
            if !handleBanner(line) then listener.err(line)
            line = reader.readLine()
        catch case _: Throwable => ()
        finally
          try reader.close()
          catch case _: Throwable => ()
      },
      "scpm-debuggee-stderr"
    )
    stderrThread.setDaemon(true)
    stderrThread.start()

    val waitThread = new Thread(
      () => {
        try
          val exitCode = process.waitFor()
          stdoutThread.join(2000)
          stderrThread.join(2000)
          if exitCode != 0 && !cancelled.get() then
            logger.warn(s"debuggee ${spec.name} exited with code $exitCode")
          promise.trySuccess(())
        catch
          case e: Throwable =>
            promise.tryFailure(e)
        finally
          try stdinWriter.close()
          catch case _: Throwable => ()
        ()
      },
      "scpm-debuggee-wait"
    )
    waitThread.setDaemon(true)
    waitThread.start()

    new CancelableFuture[Unit]:
      override def future: Future[Unit] = promise.future
      override def cancel(): Unit =
        if cancelled.compareAndSet(false, true) then
          try stdinWriter.close()
          catch case _: Throwable => ()
          try
            process.descendants().forEach(_.destroyForcibly())
            process.destroyForcibly()
            process.waitFor(2, TimeUnit.SECONDS)
          catch case _: Throwable => ()
          promise.trySuccess(())
          ()
