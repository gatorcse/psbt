package scpm.worker.linker

import org.scalajs.jsenv.Input
import org.scalajs.jsenv.nodejs.NodeJSEnv
import org.scalajs.logging.{ Level, Logger as JsLogger }
import org.scalajs.testing.adapter.TestAdapter
import sbt.testing.Framework
import scpm.worker.{ PlatformRunParams, PlatformTestOutput }

import java.nio.file.Path

final class JsTestRunnerImpl extends PlatformTestRunnerBase:
  override protected def withAdapterFrameworks[A](
      params: PlatformRunParams,
      out: PlatformTestOutput,
      candidateNames: List[String]
  )(f: List[Framework] => A): A =
    val jsLogger = new JsLogger:
      override def log(level: Level, message: => String): Unit =
        if level != Level.Debug then
          val lvl = level match
            case Level.Error => "error"
            case Level.Warn  => "warn"
            case Level.Info  => "info"
            case Level.Debug => "debug"
          out.log(lvl, message)
      override def trace(t: => Throwable): Unit = out.log("error", stackTrace(t))

    val nodeExe = params.nodeExecutable.getOrElse("node")
    val jsEnv = new NodeJSEnv(NodeJSEnv.Config().withExecutable(nodeExe))
    val input = Seq(Input.CommonJSModule(Path.of(params.linkedArtifact)))
    val adapter = new TestAdapter(jsEnv, input, TestAdapter.Config().withLogger(jsLogger))
    try
      val loaded = adapter.loadFrameworks(candidateNames.map(List(_)))
      f(validateFrameworks(candidateNames, loaded, strict = params.frameworks.nonEmpty))
    finally adapter.close()
