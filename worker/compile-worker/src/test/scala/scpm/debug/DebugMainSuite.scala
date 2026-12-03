package scpm.debug

import ch.epfl.scala.debugadapter.testing.SingleTestResult
import munit.FunSuite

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
