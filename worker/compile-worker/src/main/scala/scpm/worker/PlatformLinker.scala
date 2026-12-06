package scpm.worker

import java.net.{ URL, URLClassLoader }
import java.nio.file.Path
import java.util.concurrent.atomic.AtomicBoolean

/** Implemented in `scpm.worker.linker` and loaded dynamically with a workspace's linker jars. */
trait JsLinkerService:
  def link(id: Long, params: LinkJsParams, cancelled: AtomicBoolean, emit: Event => Unit): LinkResult

/** Implemented in `scpm.worker.linker` and loaded dynamically with a workspace's native tools jars. */
trait NativeLinkerService:
  def link(id: Long, params: LinkNativeParams, cancelled: AtomicBoolean, emit: Event => Unit): LinkResult

/** Callback sink for the forked platform test runner, implemented by `PlatformTestMain`. */
trait PlatformTestOutput:
  def log(level: String, message: String): Unit
  def suiteStart(suite: String): Unit
  def suiteEnd(suite: String, durationMs: Long): Unit
  def testCase(
      suite: String,
      name: String,
      status: String,
      durationMs: Option[Long],
      failure: Option[PlatformTestFailure]
  ): Unit

/** Implemented in `scpm.worker.linker` and loaded dynamically with JS/Native test-adapter jars. */
trait PlatformTestRunnerService:
  def run(params: PlatformRunParams, out: PlatformTestOutput): PlatformRunResult
  def discover(params: PlatformRunParams, out: PlatformTestOutput): PlatformDiscoverResult

/**
 * Caches isolated linker class loaders keyed by `linkerClasspath` so multiple workspaces or
 * versions of Scala.js / Scala Native do not collide on `compile-worker`'s own dependencies.
 */
final class LinkerLoader(capacity: Int = 4):
  private final class Loaded(val loader: URLClassLoader, val instance: AnyRef):
    def close(): Unit = loader.close()

  private val cache = LeasingCache[(String, List[String]), Loaded](
    capacity,
    { case (className, cp) => load(className, cp) },
    _.close()
  )

  def useJs[A](classpath: List[String])(f: JsLinkerService => A): A =
    cache.use(("scpm.worker.linker.JsLinkerImpl", classpath))(l => f(l.instance.asInstanceOf[JsLinkerService]))

  def useNative[A](classpath: List[String])(f: NativeLinkerService => A): A =
    cache.use(("scpm.worker.linker.NativeLinkerImpl", classpath))(l => f(l.instance.asInstanceOf[NativeLinkerService]))

  def useTestRunner[A](platform: String, classpath: List[String])(f: PlatformTestRunnerService => A): A =
    val cls = platform match
      case "js"     => "scpm.worker.linker.JsTestRunnerImpl"
      case "native" => "scpm.worker.linker.NativeTestRunnerImpl"
      case other    => throw new IllegalArgumentException(s"unsupported platform: $other")
    cache.use((cls, classpath))(l => f(l.instance.asInstanceOf[PlatformTestRunnerService]))

  private def load(className: String, classpath: List[String]): Loaded =
    val parent = classOf[JsLinkerService].getClassLoader
    val workerLocation = classOf[JsLinkerService].getProtectionDomain.getCodeSource.getLocation
    val cpUrls = classpath
      .filterNot(p => Path.of(p).getFileName.toString.startsWith("scala-library-"))
      .map(p => Path.of(p).toUri.toURL)
    val urls = (workerLocation +: cpUrls).toArray
    val loader = new LinkerClassLoader(urls, parent)
    try
      val cls = Class.forName(className, true, loader)
      val instance = cls.getDeclaredConstructor().newInstance().asInstanceOf[AnyRef]
      Loaded(loader, instance)
    catch
      case e: Throwable =>
        loader.close()
        throw e

/**
 * Child-first loader for `scpm.worker.linker.*` and linker/test-adapter libraries (`org.scalajs.*`,
 * `scala.scalanative.*`, `sbt.testing.*`, `scala.collection.compat.*`), delegating JDK, core Scala
 * library, and shared worker APIs (`scpm.worker.*` excluding `scpm.worker.linker.*`) to `parent`.
 */
private final class LinkerClassLoader(urls: Array[URL], parent: ClassLoader) extends URLClassLoader(urls, parent):
  override def loadClass(name: String, resolve: Boolean): Class[?] =
    synchronized {
      Option(findLoadedClass(name)) match
        case Some(c) =>
          if resolve then resolveClass(c)
          c
        case None =>
          val c =
            if shouldDelegateFirst(name) then super.loadClass(name, false)
            else
              try findClass(name)
              catch case _: ClassNotFoundException => super.loadClass(name, false)
          if resolve then resolveClass(c)
          c
    }

  private def shouldDelegateFirst(name: String): Boolean =
    name.startsWith("java.") ||
      name.startsWith("javax.") ||
      name.startsWith("jdk.") ||
      name.startsWith("sun.") ||
      (name.startsWith("scala.") &&
        !name.startsWith("scala.scalanative.") &&
        !name.startsWith("scala.collection.compat.") &&
        !name.startsWith("scala.collection.parallel.")) ||
      (name.startsWith("scpm.worker.") && !name.startsWith("scpm.worker.linker."))
