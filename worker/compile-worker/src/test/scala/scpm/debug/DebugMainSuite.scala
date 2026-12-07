package scpm.debug

import ch.epfl.scala.debugadapter.{DebugToolsResolver, Debuggee, DebuggeeListener, JavaRuntime, Logger, LoopbackDebugServer, ScalaVersion, UnmanagedEntry}
import ch.epfl.scala.debugadapter.testing.SingleTestResult
import munit.FunSuite

import java.io.Closeable
import java.net.InetSocketAddress
import java.nio.file.{Files, Paths}
import scala.concurrent.duration.*
import scala.concurrent.{Await, ExecutionContext, Future, Promise}
import scala.util.{Failure, Try}

class DebugMainSuite extends FunSuite:
  test("parseJdwpPort handles host:port, bare port, and unrelated lines") {
    assertEquals(DebugMain.parseJdwpPort("Listening for transport dt_socket at address: 54321"), Some(54321))
    assertEquals(DebugMain.parseJdwpPort("Listening for transport dt_socket at address: 127.0.0.1:41234"), Some(41234))
    assertEquals(DebugMain.parseJdwpPort("Hello world"), None)
    assertEquals(DebugMain.parseJdwpPort("Listening for transport dt_socket at address: 0"), None)
  }

  test("DebugSpec encodes and decodes with optional fields") {
    val spec = DebugSpec(
      mode = "test",
      name = "app@jvm-3:test",
      scalaVersion = Some("3.9.0"),
      javaHome = Some("/jdk"),
      javaBin = "/jdk/bin/java",
      workingDirectory = "/ws",
      env = Map("FOO" -> "bar"),
      jvmOptions = List("-Xmx256m"),
      mainClass = None,
      arguments = Nil,
      runtimeClasspath = List("/res", "/classes", "/lib.jar"),
      testRunnerClasspath = List("/runner.jar"),
      testRun = Some(TestRunSpec("app@jvm-3", List("/test-classes"), List("MySuite"), List("works"))),
      scalaCompilerClasspath = List("/compiler.jar"),
      modules = List(ModuleSpec("app@jvm-3", Some("3.9.0"), List("-deprecation"), "/classes", List("/src"))),
      libraries = List(LibrarySpec("scala3-library_3", "3.9.0", "/lib.jar", Some("/lib-sources.jar"))),
      unmanagedEntries = List("/resources")
    )
    val decoded = DebugSpec.decode(DebugSpec.encode(spec))
    assertEquals(decoded, spec)
  }

  test("toSingleTestSummary maps passed, failed with location, and skipped events") {
    val passed = DebugMain.toSingleTestSummary(
      TestRunnerEvent(t = "test.case", suite = Some("S"), name = Some("ok"), status = Some("passed"), durationMs = Some(12))
    )
    passed match
      case p: SingleTestResult.Passed =>
        assertEquals(p.testName, "ok")
        assertEquals(p.duration, 12L)
      case other => fail(s"expected Passed, got $other")

    val failed = DebugMain.toSingleTestSummary(
      TestRunnerEvent(
        t = "test.case",
        suite = Some("S"),
        name = Some("boom"),
        status = Some("failed"),
        durationMs = Some(5),
        failure = Some(TestRunnerFailure(Some("bad"), Some("S.scala"), Some(42), Some("trace")))
      )
    )
    failed match
      case f: SingleTestResult.Failed =>
        assertEquals(f.testName, "boom")
        assertEquals(f.duration, 5L)
        assert(f.error.contains("boom - bad"))
        assertEquals(f.stackTrace, "trace")
        assertEquals(f.location.file, "S.scala")
        assertEquals(f.location.line, 42)
      case other => fail(s"expected Failed, got $other")

    val skipped = DebugMain.toSingleTestSummary(
      TestRunnerEvent(t = "test.case", suite = Some("S"), name = Some("ign"), status = Some("ignored"))
    )
    skipped match
      case s: SingleTestResult.Skipped => assertEquals(s.testName, "ign")
      case other => fail(s"expected Skipped, got $other")
  }

  test("terminalFailureMessage extracts runner bad_request errors and crashed status") {
    val badReq = DebugMain.decodeTestRunnerEnvelope("""{"id":1,"error":{"code":"bad_request","message":"unknown target"}}""")
    assertEquals(DebugMain.terminalFailureMessage(badReq), Some("bad_request: unknown target"))

    val crashed = DebugMain.decodeTestRunnerEnvelope("""{"id":1,"result":{"status":"crashed","message":"boom"}}""")
    assertEquals(DebugMain.terminalFailureMessage(crashed), Some("boom"))

    val ok = DebugMain.decodeTestRunnerEnvelope("""{"id":1,"result":{"status":"ok"}}""")
    assertEquals(DebugMain.terminalFailureMessage(ok), None)
  }

  test("LoopbackDebugServer binds strictly to loopback") {
    given ExecutionContext = ExecutionContext.global
    val dummyDebuggee = new Debuggee:
      def name = "dummy"
      def scalaVersion = ScalaVersion("3.9.0")
      def run(listener: DebuggeeListener) =
        val p = Promise[Unit]()
        new ch.epfl.scala.debugadapter.CancelableFuture[Unit]:
          def future: Future[Unit] = p.future
          def cancel(): Unit =
            p.trySuccess(())
            ()
      def modules = Nil
      def libraries = Nil
      def unmanagedEntries: Seq[UnmanagedEntry] = Nil
      def javaRuntime: Option[JavaRuntime] = None
      def observeClassUpdates(onClassUpdate: Seq[String] => Unit): Closeable = () => ()
    val dummyResolver = new DebugToolsResolver:
      def resolveExpressionCompiler(sv: ScalaVersion): Try[ClassLoader] = Failure(new RuntimeException("unused"))
      def resolveDecoder(sv: ScalaVersion): Try[Seq[java.nio.file.Path]] = Failure(new RuntimeException("unused"))
    val dummyLogger = new Logger:
      def debug(msg: => String): Unit = ()
      def info(msg: => String): Unit = ()
      def warn(msg: => String): Unit = ()
      def error(msg: => String): Unit = ()
      def trace(t: => Throwable): Unit = ()
    val server = LoopbackDebugServer(dummyDebuggee, dummyResolver, dummyLogger)
    try
      assert(server.serverSocket.getInetAddress.isLoopbackAddress, s"expected loopback, got ${server.serverSocket.getInetAddress}")
      assertEquals(server.uri.getHost, "127.0.0.1")
    finally server.close()
  }

  test("ScpmDebuggee fails promptly when the JVM exits before listening") {
    val isWin = System.getProperty("os.name").toLowerCase(java.util.Locale.ROOT).contains("win")
    val javaBin = Paths.get(System.getProperty("java.home"), "bin", if isWin then "java.exe" else "java")
    assume(Files.isExecutable(javaBin), "java executable required")
    val spec = DebugSpec(
      mode = "main",
      name = "bad-jvm",
      scalaVersion = Some("3.9.0"),
      javaHome = Some(System.getProperty("java.home")),
      javaBin = javaBin.toString,
      workingDirectory = System.getProperty("user.dir"),
      env = Map.empty,
      jvmOptions = List("-Xmxinvalid"),
      mainClass = Some("unused.Main"),
      arguments = Nil,
      runtimeClasspath = Nil,
      testRunnerClasspath = Nil,
      testRun = None,
      scalaCompilerClasspath = Nil,
      modules = Nil,
      libraries = Nil,
      unmanagedEntries = Nil
    )
    val logger = new Logger:
      def debug(msg: => String): Unit = ()
      def info(msg: => String): Unit = ()
      def warn(msg: => String): Unit = ()
      def error(msg: => String): Unit = ()
      def trace(t: => Throwable): Unit = ()
    val listener = new DebuggeeListener:
      def onListening(address: InetSocketAddress): Unit = ()
      def out(line: String): Unit = ()
      def err(line: String): Unit = ()
      def testResult(data: ch.epfl.scala.debugadapter.testing.TestSuiteSummary): Unit = ()
    val handle = new ScpmDebuggee(spec, logger, _ => ()).run(listener)
    val err = Await.result(handle.future.failed, 10.seconds)
    assert(err.getMessage.contains("exited before listening"), s"unexpected error: ${err.getMessage}")
  }

  test("ScpmDebuggee test mode reports JDWP port and cancels promptly with large stdin request") {
    val isWin = System.getProperty("os.name").toLowerCase(java.util.Locale.ROOT).contains("win")
    val javaBin = Paths.get(System.getProperty("java.home"), "bin", if isWin then "java.exe" else "java")
    assume(Files.isExecutable(javaBin), "java executable required")
    val bigFilters = (1 to 5000).map(i => s"com.example.very.long.package.name.SuiteNumber$i").toList
    val spec = DebugSpec(
      mode = "test",
      name = "big-test",
      scalaVersion = Some("3.9.0"),
      javaHome = Some(System.getProperty("java.home")),
      javaBin = javaBin.toString,
      workingDirectory = System.getProperty("user.dir"),
      env = Map.empty,
      jvmOptions = Nil,
      mainClass = None,
      arguments = Nil,
      runtimeClasspath = List(System.getProperty("user.dir")),
      testRunnerClasspath = Nil,
      testRun = Some(TestRunSpec("big-test", List(System.getProperty("user.dir")), filters = bigFilters, testNames = Nil)),
      scalaCompilerClasspath = Nil,
      modules = Nil,
      libraries = Nil,
      unmanagedEntries = Nil
    )
    val logger = new Logger:
      def debug(msg: => String): Unit = ()
      def info(msg: => String): Unit = ()
      def warn(msg: => String): Unit = ()
      def error(msg: => String): Unit = ()
      def trace(t: => Throwable): Unit = ()
    val listeningPromise = Promise[InetSocketAddress]()
    val listener = new DebuggeeListener:
      def onListening(address: InetSocketAddress): Unit =
        listeningPromise.trySuccess(address)
        ()
      def out(line: String): Unit = ()
      def err(line: String): Unit = ()
      def testResult(data: ch.epfl.scala.debugadapter.testing.TestSuiteSummary): Unit = ()
    val handle = new ScpmDebuggee(spec, logger, _ => ()).run(listener)
    try
      val addr = Await.result(listeningPromise.future, 10.seconds)
      assert(addr.getPort > 0)
      given ExecutionContext = ExecutionContext.global
      val cancelDone = Future(handle.cancel())
      Await.result(cancelDone, 5.seconds)
      Await.result(handle.future, 5.seconds)
    finally handle.cancel()
  }

  test("ScpmDebuggee refuses to launch when adapter is already closing") {
    val spec = DebugSpec(
      mode = "main",
      name = "closing-test",
      scalaVersion = Some("3.9.0"),
      javaHome = Some(System.getProperty("java.home")),
      javaBin = "java",
      workingDirectory = System.getProperty("user.dir"),
      mainClass = Some("unused.Main")
    )
    val logger = new Logger:
      def debug(msg: => String): Unit = ()
      def info(msg: => String): Unit = ()
      def warn(msg: => String): Unit = ()
      def error(msg: => String): Unit = ()
      def trace(t: => Throwable): Unit = ()
    val listener = new DebuggeeListener:
      def onListening(address: InetSocketAddress): Unit = ()
      def out(line: String): Unit = ()
      def err(line: String): Unit = ()
      def testResult(data: ch.epfl.scala.debugadapter.testing.TestSuiteSummary): Unit = ()
    var registered = false
    val handle = new ScpmDebuggee(spec, logger, _ => registered = true, _ => (), () => true).run(listener)
    val err = Await.result(handle.future.failed, 5.seconds)
    assert(err.getMessage.contains("shutting down"), s"unexpected error: ${err.getMessage}")
    assert(!registered)
  }
