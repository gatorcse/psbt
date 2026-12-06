package scpm.worker

import com.github.plokhotnyuk.jsoniter_scala.core.*
import com.github.plokhotnyuk.jsoniter_scala.macros.*

import java.io.{ BufferedReader, ByteArrayInputStream, FileDescriptor, FileOutputStream, InputStreamReader, PrintStream }
import java.nio.charset.StandardCharsets.UTF_8
import java.util.concurrent.atomic.AtomicBoolean
import scala.util.control.NonFatal

/**
 * Forked test runner for Scala.js (`NodeJSEnv` + `TestAdapter`) and Scala Native (`TestAdapter`).
 *
 * Speaks the exact same JSON-line protocol on stdin/stdout as `scpm.testrunner.Main` (`run`,
 * `discover`, `test.suite.start`, `test.case`, `test.suite.end`, `log`).
 */
object PlatformTestMain:
  private final case class FailurePayload(
      message: Option[String],
      file: Option[String],
      line: Option[Int],
      stackTrace: Option[String]
  )
  private final case class TestCaseEvent(
      t: String = "test.case",
      suite: String,
      name: String,
      status: String,
      durationMs: Option[Long],
      failure: Option[FailurePayload] = None
  )
  private final case class SuiteStartEvent(t: String = "test.suite.start", suite: String)
  private final case class SuiteEndEvent(t: String = "test.suite.end", suite: String, durationMs: Long)
  private final case class LogEvent(t: String = "log", level: String, message: String)
  private final case class EventNotification(method: String = "event", params: RawJson)
  private final case class RunResponse(id: Long, result: PlatformRunResult)
  private final case class DiscoverResponse(id: Long, result: PlatformDiscoverResult)
  private final case class TestErrorResponse(id: Option[Long], error: ErrorBody)

  private given JsonValueCodec[TestCaseEvent] =
    JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false).withTransientNone(false))
  private given JsonValueCodec[SuiteStartEvent] =
    JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false))
  private given JsonValueCodec[SuiteEndEvent] =
    JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false))
  private given JsonValueCodec[LogEvent] =
    JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false))
  private given JsonValueCodec[EventNotification] =
    JsonCodecMaker.make(CodecMakerConfig.withTransientDefault(false))
  private given JsonValueCodec[RunResponse] = JsonCodecMaker.make
  private given JsonValueCodec[DiscoverResponse] = JsonCodecMaker.make
  private given JsonValueCodec[TestErrorResponse] =
    JsonCodecMaker.make(CodecMakerConfig.withTransientNone(false))

  def main(args: Array[String]): Unit =
    val protocol = PrintStream(FileOutputStream(FileDescriptor.out), false, UTF_8)
    val stdin = BufferedReader(InputStreamReader(System.in, UTF_8))
    val line = stdin.readLine()
    if line == null then failBadRequest(protocol, None, "no request on stdin")

    def writeJson[A: JsonValueCodec](value: A): Unit =
      val bytes = writeToArray(value)
      protocol.synchronized {
        protocol.write(bytes)
        protocol.write('\n')
        protocol.flush()
      }

    var reqId: Long = 0L
    var method: String = ""
    var params: PlatformRunParams = null
    try
      val req = readFromString[Request](line, RawJson.readerConfig)
      reqId = req.id
      method = req.method
      if method != "run" && method != "discover" then
        writeJson(TestErrorResponse(Some(reqId), ErrorBody("unknown_method", s"unknown method: $method")))
        System.exit(2)
      params = req.params.decode[PlatformRunParams]
    catch
      case e: JsonReaderException =>
        val id =
          try Some(readFromString[RequestId](line, RawJson.readerConfig).id)
          catch case _: JsonReaderException => None
        failBadRequest(protocol, id, Option(e.getMessage).getOrElse(e.toString))
      case NonFatal(e) =>
        failBadRequest(protocol, Option.when(reqId != 0L)(reqId), Option(e.getMessage).getOrElse(e.toString))

    val out = new PlatformTestOutput:
      private def notifyRaw(raw: RawJson): Unit = writeJson(EventNotification(params = raw))
      override def log(level: String, message: String): Unit =
        notifyRaw(RawJson.encode(LogEvent(level = level, message = message)))
      override def suiteStart(suite: String): Unit =
        notifyRaw(RawJson.encode(SuiteStartEvent(suite = suite)))
      override def suiteEnd(suite: String, durationMs: Long): Unit =
        notifyRaw(RawJson.encode(SuiteEndEvent(suite = suite, durationMs = durationMs)))
      override def testCase(
          suite: String,
          name: String,
          status: String,
          durationMs: Option[Long],
          failure: Option[PlatformTestFailure]
      ): Unit =
        val f = failure.map(x => FailurePayload(x.message, x.file, x.line, x.stackTrace))
        notifyRaw(
          RawJson.encode(TestCaseEvent(suite = suite, name = name, status = status, durationMs = durationMs, failure = f))
        )

    def logPrintStream(level: String): PrintStream =
      val buf = new java.io.ByteArrayOutputStream()
      val stream = new java.io.OutputStream:
        override def write(b: Int): Unit = synchronized {
          if b == '\n' then
            flush()
          else buf.write(b)
        }
        override def flush(): Unit = synchronized {
          if buf.size() > 0 then
            out.log(level, buf.toString(UTF_8))
            buf.reset()
        }
        override def close(): Unit = flush()
      PrintStream(stream, true, UTF_8)

    val stdout = logPrintStream("info")
    val stderr = logPrintStream("error")
    System.setOut(stdout)
    System.setErr(stderr)
    System.setIn(ByteArrayInputStream(Array.empty))

    val answered = AtomicBoolean()
    val watcher = Thread(
      () =>
        try
          while stdin.readLine() != null do ()
          if !answered.get() then
            out.log("error", "the parent process closed stdin; stopping tests")
            System.exit(1)
        catch case _: Throwable => (),
      "scpm-parent-watch"
    )
    watcher.setDaemon(true)
    watcher.start()

    val loader = LinkerLoader(capacity = 1)
    if method == "discover" then
      val res =
        try loader.useTestRunner(params.platform, params.linkerClasspath)(_.discover(params, out))
        catch
          case e: Throwable =>
            e.printStackTrace()
            PlatformDiscoverResult("crashed", Nil, Some(Option(e.getMessage).filter(_.nonEmpty).getOrElse(e.toString)))
      stdout.close()
      stderr.close()
      answered.set(true)
      writeJson(DiscoverResponse(reqId, res))
      System.exit(0)
    else
      val res =
        try loader.useTestRunner(params.platform, params.linkerClasspath)(_.run(params, out))
        catch
          case e: Throwable =>
            e.printStackTrace()
            PlatformRunResult("crashed", 0, 0, 0, 0L, Some(Option(e.getMessage).filter(_.nonEmpty).getOrElse(e.toString)))
      stdout.close()
      stderr.close()
      answered.set(true)
      writeJson(RunResponse(reqId, res))
      System.exit(0)

  private def failBadRequest(protocol: PrintStream, id: Option[Long], message: String): Unit =
    val bytes = writeToArray(TestErrorResponse(id, ErrorBody("bad_request", message)))
    protocol.write(bytes)
    protocol.write('\n')
    protocol.flush()
    System.exit(2)
