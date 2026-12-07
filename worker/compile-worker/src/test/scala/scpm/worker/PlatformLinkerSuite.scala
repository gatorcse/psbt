package scpm.worker

import java.io.{ ByteArrayInputStream, ByteArrayOutputStream }
import java.nio.charset.StandardCharsets.UTF_8
import java.nio.file.Files
import java.util.concurrent.atomic.AtomicBoolean

class PlatformLinkerSuite extends munit.FunSuite:
  private val jar = Files.createTempFile("scpm-linker", ".jar").toString
  private val tmpDir = Files.createTempDirectory("scpm-link-test")

  test("Validation.linkJs checks required fields and paths") {
    val valid = LinkJsParams(
      target = "app@js-3#link",
      linkerClasspath = List(jar),
      classpath = List(tmpDir.toString),
      outputDir = tmpDir.resolve("out").toString,
      mainClass = Some("app.Main")
    )
    assertEquals(Validation.linkJs(valid), Nil)

    val bad = valid.copy(linkerClasspath = Nil, outputDir = "rel", mainClass = None, test = false)
    val problems = Validation.linkJs(bad)
    assert(problems.exists(_.contains("outputDir: not an absolute path")), problems)
    assert(problems.exists(_.contains("linkerClasspath: empty")), problems)
    assert(problems.exists(_.contains("mainClass: required when test is false")), problems)

    assertEquals(Validation.linkJs(valid.copy(mainClass = None, test = true)), Nil)
  }

  test("Validation.linkNative checks required fields and paths") {
    val valid = LinkNativeParams(
      target = "app@native-3#link",
      linkerClasspath = List(jar),
      classpath = List(tmpDir.toString),
      baseDir = tmpDir.resolve("native-out").toString,
      moduleName = "app",
      mainClass = Some("app.Main")
    )
    assertEquals(Validation.linkNative(valid), Nil)

    val bad = valid.copy(linkerClasspath = List("/nope/tools.jar"), moduleName = "  ", mainClass = None)
    val problems = Validation.linkNative(bad)
    assert(problems.exists(_.contains("linkerClasspath: no such file")), problems)
    assert(problems.exists(_.contains("moduleName: empty")), problems)
    assert(problems.exists(_.contains("mainClass: required when test is false")), problems)
  }

  test("Server rejects invalid linkJs and linkNative requests with bad_request") {
    val out = ByteArrayOutputStream()
    val compiler = new CompileService:
      override def compile(id: Long, params: CompileParams, cancelled: AtomicBoolean, emit: Event => Unit): CompileResult =
        CompileResult(CompileStatus.Ok, 0L, 0, noop = true)
    val req1 = """{"id":1,"method":"linkJs","params":{"target":"t","linkerClasspath":null,"outputDir":"rel"}}"""
    val req2 = """{"id":2,"method":"linkNative","params":{"target":"t","linkerClasspath":[],"baseDir":"rel","moduleName":""}}"""
    val req3 = """{"id":3,"method":"shutdown","params":{}}"""
    val in = ByteArrayInputStream(s"$req1\n$req2\n$req3\n".getBytes(UTF_8))
    Server(Output(out), compiler, _ => ()).serve(in)
    val lines = out.toString(UTF_8).linesIterator.toList
    assertEquals(lines.size, 3)
    assert(lines(0).contains("bad_request"), lines(0))
    assert(lines(1).contains("bad_request"), lines(1))
    assert(lines(2).contains("\"id\":3"), lines(2))
  }
