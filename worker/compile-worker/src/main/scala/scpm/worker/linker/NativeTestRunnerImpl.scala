package scpm.worker.linker

import sbt.testing.Framework
import scala.scalanative.build.Logger as NativeLogger
import scala.scalanative.testinterface.adapter.TestAdapter
import scpm.worker.{ PlatformRunParams, PlatformTestOutput }

import java.nio.file.Path

final class NativeTestRunnerImpl extends PlatformTestRunnerBase:
  override protected def withAdapterFrameworks[A](
      params: PlatformRunParams,
      out: PlatformTestOutput,
      candidateNames: List[String]
  )(f: List[Framework] => A): A =
    val nativeLogger = new NativeLogger:
      override def trace(msg: Throwable): Unit = out.log("error", stackTrace(msg))
      override def debug(msg: String): Unit = ()
      override def info(msg: String): Unit = out.log("info", msg)
      override def warn(msg: String): Unit = out.log("warn", msg)
      override def error(msg: String): Unit = out.log("error", msg)

    val adapter = new TestAdapter(
      TestAdapter.Config()
        .withBinaryFile(Path.of(params.linkedArtifact).toFile)
        .withEnvVars(sys.env)
        .withLogger(nativeLogger)
    )
    try
      val loaded = adapter.loadFrameworks(candidateNames.map(List(_)))
      f(validateFrameworks(candidateNames, loaded, strict = params.frameworks.nonEmpty))
    finally adapter.close()
