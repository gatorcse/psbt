package ch.epfl.scala.debugadapter

import ch.epfl.scala.debugadapter.internal.DebugSession

import java.net.{InetAddress, ServerSocket, URI}
import java.util.concurrent.atomic.AtomicReference
import scala.concurrent.{ExecutionContext, Future}
import scala.util.control.NonFatal

/**
 * Wraps `internal.DebugSession` with a loopback-bound `ServerSocket` (`127.0.0.1`) since
 * `DebugServer.Address` in scala-debug-adapter 4.2.13 binds the wildcard address.
 */
final class LoopbackDebugServer private (
    debuggee: Debuggee,
    resolver: DebugToolsResolver,
    logger: Logger,
    config: DebugConfig
)(using ExecutionContext):
  private var closedServer = false
  private val onGoingSession = new AtomicReference[DebugSession]()
  private val lock = new Object()

  val serverSocket = new ServerSocket(0, 1, InetAddress.getLoopbackAddress)
  val uri: URI = URI.create(s"tcp://127.0.0.1:${serverSocket.getLocalPort}")

  def run(): Future[Unit] = start().map(_ => this.close())

  private def start(): Future[Unit] =
    for
      session <- Future(connect())
      exitStatus <- session.exitStatus
      _ = session.close()
      _ <- exitStatus match
        case DebugSession.Restarted => start()
        case _ => Future.successful(())
    yield ()

  private def connect(): DebugSession =
    val socket = serverSocket.accept()
    val session = DebugSession(socket, debuggee, resolver, logger, config)
    lock.synchronized {
      if closedServer then session.close()
      else
        onGoingSession.set(session)
        session.start()
      session
    }

  def close(): Unit =
    lock.synchronized {
      if !closedServer then
        closedServer = true
        logger.info(s"Closing debug server $uri")
        try
          onGoingSession.getAndUpdate { session =>
            if session != null then session.close()
            null
          }
          serverSocket.close()
        catch
          case NonFatal(e) =>
            logger.warn(s"Could not close debug server listening on $uri due to: ${e.getMessage}")
    }

object LoopbackDebugServer:
  def apply(
      debuggee: Debuggee,
      resolver: DebugToolsResolver,
      logger: Logger,
      config: DebugConfig = DebugConfig.default
  )(using ExecutionContext): LoopbackDebugServer =
    new LoopbackDebugServer(debuggee, resolver, logger, config)
