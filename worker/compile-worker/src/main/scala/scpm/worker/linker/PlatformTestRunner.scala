package scpm.worker.linker

import sbt.testing.*
import scpm.worker.*

import java.io.{ PrintWriter, StringWriter }
import java.lang.annotation.Annotation
import java.net.URLClassLoader
import java.nio.file.{ Files, Path }
import java.util.regex.Pattern
import scala.collection.mutable
import scala.util.control.NonFatal

/** Shared `sbt.testing` suite discovery and runner loop for JS and Native test adapters. */
abstract class PlatformTestRunnerBase extends PlatformTestRunnerService:
  protected val KnownFrameworks: List[String] = List(
    "munit.Framework",
    "org.scalatest.tools.Framework",
    "weaver.framework.CatsEffect",
    "zio.test.sbt.ZTestFramework",
    "utest.runner.Framework",
    "org.specs2.runner.Specs2Framework",
    "org.scalacheck.ScalaCheckFramework",
    "org.scalajs.junit.JUnitFramework",
    "scala.scalanative.junit.JUnitFramework",
    "com.novocode.junit.JUnitFramework"
  )

  protected def withAdapterFrameworks[A](
      params: PlatformRunParams,
      out: PlatformTestOutput,
      candidateNames: List[String]
  )(f: List[Framework] => A): A

  override def discover(params: PlatformRunParams, out: PlatformTestOutput): PlatformDiscoverResult =
    withRunContext(params, out) { (frameworks, discoveryLoader) =>
      val suites = discoverSuites(params, frameworks, discoveryLoader).map { (fw, taskDefs) =>
        PlatformDiscoveredSuite(fw.name(), taskDefs.map(_.fullyQualifiedName()))
      }
      PlatformDiscoverResult("ok", suites)
    }

  override def run(params: PlatformRunParams, out: PlatformTestOutput): PlatformRunResult =
    val startNanos = System.nanoTime()
    var passed = 0
    var failed = 0
    var skipped = 0
    var crashed = false

    withRunContext(params, out) { (frameworks, discoveryLoader) =>
      val suites = discoverSuites(params, frameworks, discoveryLoader)
      if frameworks.isEmpty then out.log("warn", "no test framework found on the classpath")
      else if suites.isEmpty && params.filters.nonEmpty then
        out.log("warn", s"no test suites match the filters ${params.filters.mkString(", ")}")
      else if suites.isEmpty then
        out.log("warn", s"no test suites found in ${params.testClassesDirs.mkString(", ")}")

      val loggers: Array[Logger] = Array(new Logger:
        override def ansiCodesSupported(): Boolean = false
        override def error(msg: String): Unit = out.log("error", msg)
        override def warn(msg: String): Unit = out.log("warn", msg)
        override def info(msg: String): Unit = out.log("info", msg)
        override def debug(msg: String): Unit = out.log("debug", msg)
        override def trace(t: Throwable): Unit = out.log("error", stackTrace(t)))

      def reportEvent(event: sbt.testing.Event, taskSuite: String): Unit =
        val statusStr = event.status() match
          case Status.Success  => passed += 1; "passed"
          case Status.Failure  => failed += 1; "failed"
          case Status.Error    => failed += 1; "error"
          case Status.Skipped  => skipped += 1; "skipped"
          case Status.Ignored  => skipped += 1; "ignored"
          case Status.Canceled => skipped += 1; "canceled"
          case Status.Pending  => skipped += 1; "pending"
        val suite =
          if event.fullyQualifiedName().startsWith(taskSuite + ".") then taskSuite
          else event.fullyQualifiedName()
        val rawName = event.selector() match
          case s: TestSelector         => s.testName()
          case s: NestedTestSelector   => s.testName()
          case s: TestWildcardSelector => s.testWildcard()
          case _                       => suite
        val name = if rawName.startsWith(suite + ".") then rawName.substring(suite.length + 1) else rawName
        val isFailure = statusStr == "failed" || statusStr == "error"
        val failure =
          if !isFailure then None
          else
            val t = if event.throwable().isDefined then Some(event.throwable().get()) else None
            val frame = t.flatMap(ex => suiteFrame(ex, suite))
            Some(
              PlatformTestFailure(
                message = t.map(ex => String.valueOf(ex.getMessage)),
                file = frame.map(sourcePath),
                line = frame.map(_.getLineNumber),
                stackTrace = t.map(stackTrace)
              )
            )
        val dur = Option.when(event.duration() >= 0)(event.duration())
        out.testCase(suite, name, statusStr, dur, failure)

      for (framework, taskDefs) <- suites do
        val runner = framework.runner(Array.empty, Array.empty, discoveryLoader)
        val queue = mutable.ArrayDeque.from(runner.tasks(taskDefs.toArray))
        while queue.nonEmpty do
          val task = queue.removeHead()
          val suite = task.taskDef().fullyQualifiedName()
          out.suiteStart(suite)
          val suiteStart = System.nanoTime()
          try
            val next = task.execute(event => reportEvent(event, suite), loggers)
            if next != null then queue.appendAll(next)
          catch
            case NonFatal(t) =>
              crashed = true
              out.log("error", s"suite $suite crashed:\n${stackTrace(t)}")
          out.suiteEnd(suite, (System.nanoTime() - suiteStart) / 1_000_000L)
        val summary = runner.done()
        if summary != null && summary.trim.nonEmpty then out.log("info", summary)

      val status = if crashed then "crashed" else if failed > 0 then "failed" else "ok"
      PlatformRunResult(status, passed, failed, skipped, (System.nanoTime() - startNanos) / 1_000_000L)
    }

  private def withRunContext[A](params: PlatformRunParams, out: PlatformTestOutput)(
      f: (List[Framework], ClassLoader) => A
  ): A =
    val candidateNames = if params.frameworks.nonEmpty then params.frameworks else KnownFrameworks
    val cpUrls = (params.testClassesDirs ++ params.classpath)
      .distinct
      .map(p => Path.of(p))
      .filter(Files.exists(_))
      .map(_.toUri.toURL)
      .toArray
    val discoveryLoader = new URLClassLoader(cpUrls, classOf[Framework].getClassLoader)
    try withAdapterFrameworks(params, out, candidateNames)(frameworks => f(frameworks, discoveryLoader))
    finally discoveryLoader.close()

  protected def validateFrameworks(
      requested: List[String],
      loaded: List[Option[Framework]],
      strict: Boolean
  ): List[Framework] =
    if strict then
      requested.zip(loaded).map {
        case (name, None)     => throw new IllegalArgumentException(s"framework $name is not on the classpath")
        case (_, Some(found)) => found
      }
    else loaded.flatten

  protected def stackTrace(t: Throwable): String =
    val sw = StringWriter()
    t.printStackTrace(PrintWriter(sw))
    sw.toString

  private def discoverSuites(
      params: PlatformRunParams,
      frameworks: List[Framework],
      loader: ClassLoader
  ): List[(Framework, List[TaskDef])] =
    val filterPatterns = params.filters.map(glob)
    def selects(testName: String): Boolean =
      filterPatterns.isEmpty || filterPatterns.exists(_.matcher(testName).matches())
    val selectors: Array[Selector] =
      if params.testNames.isEmpty then Array(new SuiteSelector())
      else params.testNames.map(new TestSelector(_)).toArray

    val classNames = collectClassNames(params.testClassesDirs)
    val loadedCache = mutable.HashMap[String, Option[Class[?]]]()
    def loadClass(name: String): Option[Class[?]] =
      loadedCache.getOrElseUpdate(
        name,
        try Some(Class.forName(name, false, loader))
        catch case _: ClassNotFoundException | _: LinkageError => None
      )

    def isSubclass(cls: Class[?], superclassName: String): Boolean =
      loadClass(superclassName).exists(sup => sup != cls && sup.isAssignableFrom(cls))

    def isAnnotated(cls: Class[?], annotationName: String): Boolean =
      loadClass(annotationName).filter(_.isAnnotation).exists { annCls =>
        val a = annCls.asInstanceOf[Class[? <: Annotation]]
        cls.isAnnotationPresent(a) ||
        (try cls.getMethods.exists(_.isAnnotationPresent(a))
        catch case _: LinkageError => false)
      }

    def hasNoArgConstructor(cls: Class[?]): Boolean =
      try
        cls.getConstructor()
        true
      catch case _: NoSuchMethodException | _: LinkageError => false

    def matchFingerprint(className: String, fingerprints: Array[Fingerprint]): Option[Fingerprint] =
      loadClass(className).flatMap { cls =>
        if cls.isInterface || java.lang.reflect.Modifier.isAbstract(cls.getModifiers) then None
        else
          val isModule = className.endsWith("$")
          fingerprints.collectFirst {
            case sub: SubclassFingerprint
                if sub.isModule() == isModule &&
                  isSubclass(cls, sub.superclassName()) &&
                  (isModule || !sub.requireNoArgConstructor() || hasNoArgConstructor(cls)) =>
              sub
            case ann: AnnotatedFingerprint if ann.isModule() == isModule && isAnnotated(cls, ann.annotationName()) =>
              ann
          }
      }

    val claimed = mutable.HashSet[String]()
    frameworks.flatMap { fw =>
      val taskDefs = classNames.flatMap { className =>
        val testName = if className.endsWith("$") then className.dropRight(1) else className
        if claimed.contains(className) || !selects(testName) then None
        else
          matchFingerprint(className, fw.fingerprints()).map { fp =>
            claimed.add(className)
            new TaskDef(testName, fp, params.filters.contains(testName), selectors)
          }
      }
      Option.when(taskDefs.nonEmpty)((fw, taskDefs))
    }

  private def collectClassNames(classesDirs: List[String]): List[String] =
    val out = mutable.ListBuffer[String]()
    for dir <- classesDirs do
      val root = Path.of(dir)
      if Files.isDirectory(root) then
        val stream = Files.walk(root)
        try
          val rels = stream
            .iterator()
            .asScalaList
            .map(p => root.relativize(p).toString)
            .filter(f => f.endsWith(".class") && f != "module-info.class")
            .sorted
          for f <- rels do out += f.dropRight(6).replace('/', '.').replace('\\', '.')
        finally stream.close()
    out.toList

  extension [A](it: java.util.Iterator[A])
    private def asScalaList: List[A] =
      val b = List.newBuilder[A]
      while it.hasNext do b += it.next()
      b.result()

  private def glob(g: String): Pattern =
    val regex = StringBuilder()
    for literal <- g.split("((?<=[*?])|(?=[*?]))") do
      literal match
        case "*" => regex.append(".*")
        case "?" => regex.append('.')
        case _   => regex.append(Pattern.quote(literal))
    Pattern.compile(regex.toString)

  private def suiteFrame(t: Throwable, suite: String): Option[StackTraceElement] =
    t.getStackTrace.find { frame =>
      val cls = frame.getClassName
      (cls == suite || cls.startsWith(suite + "$")) && frame.getFileName != null
    }

  private def sourcePath(frame: StackTraceElement): String =
    val cls = frame.getClassName
    val dot = cls.lastIndexOf('.')
    if dot < 0 then frame.getFileName else cls.substring(0, dot).replace('.', '/') + "/" + frame.getFileName
