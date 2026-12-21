package scpk.worker

import com.github.plokhotnyuk.jsoniter_scala.core.*

class ProtocolSuite extends munit.FunSuite:
  private def fixture(name: String): String =
    scala.util.Using.resource(getClass.getResourceAsStream(s"/$name.json")) { stream =>
      new String(stream.readAllBytes(), java.nio.charset.StandardCharsets.UTF_8).trim
    }

  test("shared initialize and compile requests match the Rust client") {
    val init = readFromString[Request](fixture("initialize"))
    assertEquals((init.id, init.method), (1L, "initialize"))
    assertEquals(init.params.decode[InitializeParams], InitializeParams(Protocol.Version))
    val result = InitializeResult(Protocol.Version, "0.1.0", "25.0.2", 12345L)
    val response = readFromString[ResultResponse](fixture("initialized"))
    assertEquals(response.id, init.id)
    assertEquals(response.result.decode[InitializeResult], result)
    val encoded = writeToString(ResultResponse(init.id, RawJson.encode(result)))
    assertEquals(encoded, fixture("initialized"))

    val compile = readFromString[Request](fixture("compile"))
    assertEquals((compile.id, compile.method), (2L, "compile"))
    val params = compile.params.decode[CompileParams]
    assertEquals(params, CompileParams(
      "core@jvm-3", "3.9.0", List("c.jar"), List("l.jar"), "b.jar", List("/a.scala"),
      classesDir = "/out", analysisFile = "/out.zip", scalacOptions = List("-Werror")
    ))
    val event = Event.Diagnostic(compile.id, params.target, "error", None, None, None, "boom", None, Nil)
    assertEquals(writeToString(Notification(event)), fixture("diagnostic"))
  }

  test("requests ignore unknown fields and default missing params") {
    val request = readFromString[Request]("""{"id":7,"method":"initialize","extra":[1,2]}""")
    assertEquals((request.id, request.method), (7L, "initialize"))
    assertEquals(writeToString(request.params), "{}")
  }

  test("compile params fill in optional fields") {
    val json =
      """{"target":"core@jvm-3","scalaVersion":"3.9.0","scalaCompilerClasspath":["c.jar"],
        |"scalaLibraryClasspath":["l.jar"],"compilerBridge":"b.jar","sources":["/a.scala"],
        |"classesDir":"/out","analysisFile":"/out.zip","future":true}""".stripMargin
    val params = readFromString[Request](s"""{"id":1,"method":"compile","params":$json}""").params.decode[CompileParams]
    assertEquals(params.classpath, Nil)
    assertEquals(params.javaHome, None)
    assertEquals(params.rootPaths, Map.empty)
  }

  test("compile params require sources, but accept an empty list") {
    val base =
      """"target":"t","scalaVersion":"3.9.0","scalaCompilerClasspath":["c.jar"],
        |"scalaLibraryClasspath":["l.jar"],"compilerBridge":"b.jar","classesDir":"/out","analysisFile":"/out.zip"""".stripMargin
    intercept[JsonReaderException](readFromString[CompileParams](s"{$base}"))
    val empty = readFromString[CompileParams](s"""{$base,"sources":[]}""")
    assertEquals(empty.sources, Nil)
  }

  test("a null required list is reported; an empty one is not") {
    def raw(json: String): RawJson = readFromString[Request](s"""{"id":1,"method":"compile","params":$json}""").params
    assertEquals(
      CompileParams.nullLists(raw("""{"sources":null,"scalaCompilerClasspath":["c.jar"],"scalaLibraryClasspath":null}""")),
      List("sources: must be an array, not null", "scalaLibraryClasspath: must be an array, not null")
    )
    assertEquals(
      CompileParams.nullLists(raw("""{"sources":[],"scalaCompilerClasspath":["c.jar"],"scalaLibraryClasspath":[]}""")),
      Nil
    )
  }

  test("compile results write the status as a string and omit an absent message") {
    val json = writeToString(CompileResult(CompileStatus.Cancelled, 12, 0, noop = false))
    assertEquals(json, """{"status":"cancelled","durationMs":12,"compiledSources":0,"noop":false}""")
  }

  test("events carry their type in `t` and spell out unknown values as null") {
    val event: Event = Event.Diagnostic(1, "core", "error", None, None, None, "boom", None, Nil)
    assertEquals(
      writeToString(Notification(event)),
      """{"params":{"t":"diagnostic","requestId":1,"target":"core","severity":"error","file":null,""" +
        """"range":null,"code":null,"message":"boom","rendered":null,"actions":[]},"method":"event"}"""
    )
  }

  test("stats result encodes heap metrics") {
    val stats = StatsResult(heapUsedBytes = 1024L, heapCommittedBytes = 2048L, heapMaxBytes = 4096L)
    val encoded = writeToString(stats)
    assertEquals(encoded, """{"heapUsedBytes":1024,"heapCommittedBytes":2048,"heapMaxBytes":4096}""")
    assertEquals(readFromString[StatsResult](encoded), stats)
  }
