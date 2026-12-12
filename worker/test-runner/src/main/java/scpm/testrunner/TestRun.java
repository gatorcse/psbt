package scpm.testrunner;

import java.io.PrintWriter;
import java.io.StringWriter;
import java.lang.reflect.InvocationTargetException;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Comparator;
import java.util.Deque;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.stream.Collectors;
import sbt.testing.Event;
import sbt.testing.Framework;
import sbt.testing.Logger;
import sbt.testing.NestedTestSelector;
import sbt.testing.Runner;
import sbt.testing.Selector;
import sbt.testing.SuiteSelector;
import sbt.testing.Task;
import sbt.testing.TaskDef;
import sbt.testing.TestSelector;
import sbt.testing.TestWildcardSelector;

/** One test run: discover suites, run them through their frameworks and report every event. */
final class TestRun {
  /** Frameworks detected when the request names none, in priority order. */
  static final List<String> KNOWN_FRAMEWORKS =
      List.of(
          "munit.Framework",
          "org.scalatest.tools.Framework",
          "weaver.framework.CatsEffect",
          "zio.test.sbt.ZTestFramework",
          "utest.runner.Framework",
          "org.specs2.runner.Specs2Framework",
          "org.scalacheck.ScalaCheckFramework",
          "com.novocode.junit.JUnitFramework");

  private final RunParams params;
  private final List<Framework> frameworks;
  private final Output out;
  private final ClassLoader loader;
  private final long start = System.nanoTime();
  private int passed;
  private int failed;
  private int skipped;
  private final AtomicBoolean crashed = new AtomicBoolean();
  private final Map<String, Long> runningSuites = new ConcurrentHashMap<>();
  private final Set<Output.LogBuffer> activeBuffers = ConcurrentHashMap.newKeySet();

  TestRun(RunParams params, List<Framework> frameworks, Output out, ClassLoader loader) {
    this.params = params;
    this.frameworks = frameworks;
    this.out = out;
    this.loader = loader;
  }

  /**
   * The frameworks to run: the named ones, or every known one on the classpath.
   *
   * @throws IllegalArgumentException if a named framework is missing, or a named or detected one
   *     cannot be created
   */
  static List<Framework> frameworks(List<String> names, ClassLoader loader) {
    if (names.isEmpty()) return detect(KNOWN_FRAMEWORKS, loader);
    List<Framework> frameworks = new ArrayList<>();
    for (String name : names) {
      try {
        frameworks.add(instantiate(name, loader));
      } catch (ClassNotFoundException | NoClassDefFoundError e) {
        throw new IllegalArgumentException("framework " + name + " is not on the classpath");
      } catch (ReflectiveOperationException | LinkageError | ClassCastException e) {
        throw cannotCreate(name, e);
      }
    }
    return frameworks;
  }

  /**
   * The {@code candidates} whose class is on the classpath. One that is there but cannot be
   * created (a missing dependency, a failing initializer or constructor) is an error, not skipped:
   * skipping it could turn a broken test classpath into a run of zero tests.
   */
  static List<Framework> detect(List<String> candidates, ClassLoader loader) {
    List<Framework> frameworks = new ArrayList<>();
    for (String name : candidates) {
      try {
        frameworks.add(instantiate(name, loader));
      } catch (ClassNotFoundException e) {
        // not on the test classpath
      } catch (ReflectiveOperationException | LinkageError | ClassCastException e) {
        throw cannotCreate(name, e);
      }
    }
    return frameworks;
  }

  private static IllegalArgumentException cannotCreate(String name, Throwable e) {
    // A constructor's own exception arrives wrapped; name it rather than the wrapper.
    Throwable cause = e instanceof InvocationTargetException && e.getCause() != null ? e.getCause() : e;
    return new IllegalArgumentException("cannot create framework " + name + ": " + cause);
  }

  private static Framework instantiate(String name, ClassLoader loader) throws ReflectiveOperationException {
    return (Framework) Class.forName(name, true, loader).getDeclaredConstructor().newInstance();
  }

  /** The suites of each framework, in framework priority order; a class goes to the first. */
  private List<Map.Entry<Framework, List<TaskDef>>> suites(boolean includeDeferredGlobals) {
    Discovery discovery = new Discovery(loader);
    List<String> classNames = Discovery.classNames(params.testClassesDirs());
    Set<String> claimed = new HashSet<>();
    List<Map.Entry<Framework, List<TaskDef>>> suites = new ArrayList<>();
    for (Framework framework : frameworks) {
      List<TaskDef> taskDefs = new ArrayList<>();
      List<TaskDef> deferredGlobals = new ArrayList<>();
      List<String> deferredGlobalClasses = new ArrayList<>();
      boolean weaver = includeDeferredGlobals && isWeaver(framework);
      for (String className : classNames) {
        if (claimed.contains(className)) continue;
        String testName = Discovery.testName(className);
        if (params.selects(testName)) {
          discovery
              .match(className, framework.fingerprints())
              .ifPresent(
                  fp -> {
                    claimed.add(className);
                    taskDefs.add(new TaskDef(testName, fp, params.names(testName), selectors()));
                  });
        } else if (weaver) {
          discovery
              .match(className, framework.fingerprints())
              .filter(discovery::isWeaverGlobalResource)
              .ifPresent(
                  fp -> {
                    deferredGlobalClasses.add(className);
                    deferredGlobals.add(new TaskDef(testName, fp, false, selectors()));
                  });
        }
      }
      if (!taskDefs.isEmpty()) {
        if (!deferredGlobals.isEmpty()) {
          taskDefs.addAll(0, deferredGlobals);
          claimed.addAll(deferredGlobalClasses);
        }
        suites.add(Map.entry(framework, taskDefs));
      }
    }
    return suites;
  }

  /**
   * The {@code discover} result: {@code {"status": "ok", "suites": [{"framework": "munit",
   * "classes": ["a.FooSuite"]}]}}, without running anything.
   */
  Map<String, Object> discover() {
    List<Object> suites = new ArrayList<>();
    for (Map.Entry<Framework, List<TaskDef>> e : suites(false)) {
      Map<String, Object> item = new LinkedHashMap<>();
      item.put("framework", e.getKey().name());
      item.put("classes", e.getValue().stream().map(TaskDef::fullyQualifiedName).toList());
      suites.add(item);
    }
    Map<String, Object> result = new LinkedHashMap<>();
    result.put("status", "ok");
    result.put("suites", suites);
    return result;
  }

  Map<String, Object> run() {
    List<Map.Entry<Framework, List<TaskDef>>> suites = suites(true);
    if (suites.size() > 1 && !params.frameworkArgs().isEmpty()) {
      String names = suites.stream().map(e -> e.getKey().name()).collect(Collectors.joining(", "));
      out.log(
          "warn",
          "passing frameworkArgs to "
              + suites.size()
              + " test frameworks ("
              + names
              + "); use --suite to target a single framework if arguments are framework-specific");
    }
    for (Map.Entry<Framework, List<TaskDef>> e : suites) runFramework(e.getKey(), e.getValue());
    if (frameworks.isEmpty()) {
      out.log("warn", "no test framework found on the classpath");
    } else if (suites.isEmpty() && !params.filters().isEmpty()) {
      out.log("warn", "no test suites match the filters " + String.join(", ", params.filters()));
    } else if (suites.isEmpty()) {
      out.log(
          "warn",
          "no test suites found in " + String.join(", ", params.testClassesDirs())
              + " (is each directory on the runner's classpath?)");
    }
    return result(crashed.get() ? "crashed" : failed > 0 ? "failed" : "ok");
  }

  /** The {@code run} result with the counts so far, keys in protocol order. */
  synchronized Map<String, Object> result(String status) {
    Map<String, Object> result = new LinkedHashMap<>();
    result.put("status", status);
    result.put("passed", passed);
    result.put("failed", failed);
    result.put("skipped", skipped);
    result.put("durationMs", (System.nanoTime() - start) / 1_000_000);
    return result;
  }

  /**
   * Ends a run that the JVM is abandoning (a test called {@code System.exit}, or the CLI went
   * away): flushes any buffered suite logs, closes running suites, and returns a {@code crashed}
   * result whose {@code message} is {@code reason}. Called from a shutdown hook.
   */
  Map<String, Object> abort(String reason) {
    for (Output.LogBuffer buf : activeBuffers) {
      out.flushLogs(buf);
    }
    List<Map.Entry<String, Long>> active = new ArrayList<>(runningSuites.entrySet());
    active.sort(Comparator.comparing(Map.Entry::getKey));
    if (active.isEmpty()) {
      out.log("error", reason);
    } else {
      for (Map.Entry<String, Long> entry : active) {
        out.log("error", reason + " while suite " + entry.getKey() + " was running");
        endSuite(entry.getKey(), entry.getValue());
      }
    }
    Map<String, Object> result = result("crashed");
    result.put("message", reason);
    return result;
  }

  private Selector[] selectors() {
    if (params.testNames().isEmpty()) return new Selector[] {new SuiteSelector()};
    return params.testNames().stream().map(TestSelector::new).toArray(Selector[]::new);
  }

  private static boolean isWeaver(Framework framework) {
    return framework.getClass().getName().startsWith("weaver.");
  }

  private String[] frameworkArgs(Framework framework) {
    List<String> args = new ArrayList<>(params.frameworkArgs());
    if (isWeaver(framework)
        && !params.testNames().isEmpty()
        && !args.contains("-o")
        && !args.contains("--only")) {
      String first = params.testNames().get(0);
      args.add("-o");
      args.add("*." + first);
      if (params.testNames().size() > 1) {
        out.log(
            "warn",
            "weaver-test supports only one -t/--test filter at a time; applying '"
                + first
                + "' (use -- -o '<glob>' to match multiple tests)");
      }
    }
    return args.toArray(String[]::new);
  }

  void runFramework(Framework framework, List<TaskDef> taskDefs) {
    Runner runner = framework.runner(frameworkArgs(framework), new String[0], loader);
    try {
      Task[] rawTasks = runner.tasks(taskDefs.toArray(TaskDef[]::new));
      List<Task> initialTasks = new ArrayList<>(rawTasks.length);
      for (Task task : rawTasks) {
        if (task != null) initialTasks.add(task);
      }
      if (initialTasks.isEmpty()) return;
      if (params.parallelism() <= 1 || initialTasks.size() == 1) {
        Deque<Task> queue = new ArrayDeque<>(initialTasks);
        while (!queue.isEmpty()) {
          Task[] children = executeTask(queue.poll(), false);
          if (children != null) {
            for (Task child : children) {
              if (child != null) queue.add(child);
            }
          }
        }
      } else {
        runTasksParallel(initialTasks);
      }
    } finally {
      String summary = runner.done();
      if (summary != null && !summary.isBlank()) out.log("info", summary);
    }
  }

  private void runTasksParallel(List<Task> initialTasks) {
    AtomicInteger workerSeq = new AtomicInteger(1);
    ExecutorService pool =
        Executors.newFixedThreadPool(
            params.parallelism(),
            r -> {
              Thread t = new Thread(r, "scpm-test-worker-" + workerSeq.getAndIncrement());
              t.setDaemon(true);
              return t;
            });
    AtomicInteger pending = new AtomicInteger(initialTasks.size());
    CountDownLatch done = new CountDownLatch(1);
    try {
      for (Task task : initialTasks) {
        submitTask(pool, task, pending, done);
      }
      done.await();
    } catch (InterruptedException e) {
      Thread.currentThread().interrupt();
    } finally {
      pool.shutdownNow();
    }
  }

  private void submitTask(
      ExecutorService pool, Task task, AtomicInteger pending, CountDownLatch done) {
    try {
      pool.execute(
          () -> {
            try {
              Task[] children = executeTask(task, true);
              if (children != null && children.length > 0) {
                List<Task> valid = new ArrayList<>(children.length);
                for (Task child : children) {
                  if (child != null) valid.add(child);
                }
                if (!valid.isEmpty()) {
                  pending.addAndGet(valid.size());
                  for (Task child : valid) {
                    submitTask(pool, child, pending, done);
                  }
                }
              }
            } finally {
              if (pending.decrementAndGet() == 0) done.countDown();
            }
          });
    } catch (RejectedExecutionException e) {
      if (pending.decrementAndGet() == 0) done.countDown();
    }
  }

  private Task[] executeTask(Task task, boolean bufferLogs) {
    String suite = task.taskDef().fullyQualifiedName();
    Map<String, Object> startEvent = out.newEvent("test.suite.start");
    startEvent.put("suite", suite);
    out.event(startEvent);
    long start = System.nanoTime();
    runningSuites.put(suite, start);
    Output.LogBuffer buf = bufferLogs ? new Output.LogBuffer() : null;
    if (buf != null) {
      activeBuffers.add(buf);
      out.bindThreadBuffer(buf);
    }
    Logger[] loggers = {buf != null ? new BufferingEventLogger(buf) : new EventLogger()};
    try {
      return task.execute(event -> report(event, suite), loggers);
    } catch (Throwable t) {
      crashed.set(true);
      String msg = "suite " + suite + " crashed:\n" + stackTrace(t);
      if (buf != null) buf.add("error", msg);
      else out.log("error", msg);
      return new Task[0];
    } finally {
      System.out.flush();
      System.err.flush();
      out.flushCurrentThreadLines();
      if (buf != null) {
        out.unbindThreadBuffer();
        activeBuffers.remove(buf);
        out.flushLogs(buf);
      }
      runningSuites.remove(suite);
      endSuite(suite, start);
    }
  }

  private void endSuite(String suite, long startNanos) {
    Map<String, Object> endEvent = out.newEvent("test.suite.end");
    endEvent.put("suite", suite);
    endEvent.put("durationMs", (System.nanoTime() - startNanos) / 1_000_000);
    out.event(endEvent);
  }

  /**
   * The {@link sbt.testing.EventHandler}: one {@code test.case} event per framework event.
   *
   * <p>JUnit-style frameworks (munit, junit-interface) qualify test names with the suite name;
   * those are attributed to the running suite and the prefix is dropped from the case name.
   */
  private synchronized void report(Event event, String taskSuite) {
    String status =
        switch (event.status()) {
          case Success -> "passed";
          case Failure -> "failed";
          case Error -> "error";
          case Skipped -> "skipped";
          case Ignored -> "ignored";
          case Canceled -> "canceled";
          case Pending -> "pending";
        };
    switch (event.status()) {
      case Success -> passed++;
      case Failure, Error -> failed++;
      default -> skipped++;
    }
    String suite =
        event.fullyQualifiedName().startsWith(taskSuite + ".") ? taskSuite : event.fullyQualifiedName();
    String name = caseName(event.selector(), suite);
    Map<String, Object> e = out.newEvent("test.case");
    e.put("suite", suite);
    e.put("name", name.startsWith(suite + ".") ? name.substring(suite.length() + 1) : name);
    e.put("status", status);
    e.put("durationMs", event.duration() >= 0 ? event.duration() : null);
    boolean failure = status.equals("failed") || status.equals("error");
    if (failure) e.put("failure", failure(event, suite));
    out.event(e);
  }

  private static String caseName(Selector selector, String suite) {
    if (selector instanceof TestSelector s) return s.testName();
    if (selector instanceof NestedTestSelector s) return s.testName();
    if (selector instanceof TestWildcardSelector s) return s.testWildcard();
    return suite;
  }

  private record SourceLoc(String file, int line) {}

  private static Map<String, Object> failure(Event event, String suite) {
    Map<String, Object> f = new LinkedHashMap<>();
    Throwable t = event.throwable().isDefined() ? event.throwable().get() : null;
    f.put("message", t == null ? null : String.valueOf(t.getMessage()));
    f.put("stackTrace", t == null ? null : stackTrace(t));
    StackTraceElement frame = t == null ? null : suiteFrame(t, suite);
    if (frame != null) {
      f.put("file", sourcePath(frame));
      f.put("line", frame.getLineNumber());
    } else if (t != null) {
      SourceLoc loc = weaverLocation(t);
      f.put("file", loc == null ? null : loc.file());
      f.put("line", loc == null ? null : loc.line());
    } else {
      f.put("file", null);
      f.put("line", null);
    }
    return f;
  }

  /**
   * Extracts macro-captured {@code SourceLocation} from {@code weaver.ExpectationsFailed}, since
   * Weaver's functional assertions carry locations in data rather than exception stack frames.
   */
  private static SourceLoc weaverLocation(Throwable t) {
    if (!"weaver.ExpectationsFailed".equals(t.getClass().getName())) return null;
    try {
      Object failures = t.getClass().getMethod("failures").invoke(t);
      Object firstFailure = failures.getClass().getMethod("head").invoke(failures);
      Object locations = firstFailure.getClass().getMethod("locations").invoke(firstFailure);
      Object firstLoc = locations.getClass().getMethod("head").invoke(locations);
      String filePath = (String) firstLoc.getClass().getMethod("filePath").invoke(firstLoc);
      if (filePath == null || filePath.isEmpty()) {
        filePath = (String) firstLoc.getClass().getMethod("fileRelativePath").invoke(firstLoc);
      }
      int line = (Integer) firstLoc.getClass().getMethod("line").invoke(firstLoc);
      if (filePath == null || filePath.isEmpty() || line <= 0) return null;
      return new SourceLoc(filePath, line);
    } catch (ReflectiveOperationException | RuntimeException e) {
      return null;
    }
  }

  /** The innermost frame in the suite's own code: where the failing assertion is. */
  private static StackTraceElement suiteFrame(Throwable t, String suite) {
    for (StackTraceElement frame : t.getStackTrace()) {
      String cls = frame.getClassName();
      if ((cls.equals(suite) || cls.startsWith(suite + "$")) && frame.getFileName() != null) {
        return frame;
      }
    }
    return null;
  }

  /**
   * Bytecode only records a source's file name, so this is the conventional path relative to a
   * source root ({@code a/b/FooSuite.scala}); the CLI resolves it against the target's sources.
   */
  private static String sourcePath(StackTraceElement frame) {
    String cls = frame.getClassName();
    int dot = cls.lastIndexOf('.');
    return dot < 0 ? frame.getFileName() : cls.substring(0, dot).replace('.', '/') + "/" + frame.getFileName();
  }

  private static String stackTrace(Throwable t) {
    StringWriter sw = new StringWriter();
    t.printStackTrace(new PrintWriter(sw));
    return sw.toString();
  }

  /** Framework log output becomes {@code log} events. */
  private final class EventLogger implements Logger {
    @Override
    public boolean ansiCodesSupported() {
      return false;
    }

    @Override
    public void error(String msg) {
      out.log("error", msg);
    }

    @Override
    public void warn(String msg) {
      out.log("warn", msg);
    }

    @Override
    public void info(String msg) {
      out.log("info", msg);
    }

    @Override
    public void debug(String msg) {
      out.log("debug", msg);
    }

    @Override
    public void trace(Throwable t) {
      out.log("error", stackTrace(t));
    }
  }

  /** Buffers framework log output for one suite until the suite finishes. */
  private static final class BufferingEventLogger implements Logger {
    private final Output.LogBuffer buf;

    BufferingEventLogger(Output.LogBuffer buf) {
      this.buf = buf;
    }

    @Override
    public boolean ansiCodesSupported() {
      return false;
    }

    @Override
    public void error(String msg) {
      buf.add("error", msg);
    }

    @Override
    public void warn(String msg) {
      buf.add("warn", msg);
    }

    @Override
    public void info(String msg) {
      buf.add("info", msg);
    }

    @Override
    public void debug(String msg) {
      buf.add("debug", msg);
    }

    @Override
    public void trace(Throwable t) {
      buf.add("error", stackTrace(t));
    }
  }
}
