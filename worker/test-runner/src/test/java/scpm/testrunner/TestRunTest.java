package scpm.testrunner;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertThrows;
import static org.junit.Assert.assertTrue;

import java.io.ByteArrayOutputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.Test;
import sbt.testing.EventHandler;
import sbt.testing.Fingerprint;
import sbt.testing.Logger;
import sbt.testing.Runner;
import sbt.testing.SuiteSelector;
import sbt.testing.SubclassFingerprint;
import sbt.testing.Task;
import sbt.testing.TaskDef;

public class TestRunTest {
  private final ClassLoader loader = TestRunTest.class.getClassLoader();

  @Test
  public void detectsTheCommonFrameworks() {
    assertTrue(TestRun.KNOWN_FRAMEWORKS.contains("org.scalacheck.ScalaCheckFramework"));
    assertTrue(TestRun.KNOWN_FRAMEWORKS.contains("munit.Framework"));
  }

  @Test
  public void autoDetectionSkipsFrameworksThatAreNotOnTheClasspath() {
    // junit-interface is on this test classpath; the Scala frameworks are not.
    assertEquals(
        List.of("com.novocode.junit.JUnitFramework"),
        TestRun.frameworks(List.of(), loader).stream().map(f -> f.getClass().getName()).toList());
  }

  /** A framework class that is on the classpath but cannot be created. */
  public static final class BrokenFramework {
    public BrokenFramework() {
      throw new IllegalStateException("missing dependency");
    }
  }

  @Test
  public void autoDetectionReportsAFrameworkThatIsPresentButCannotBeCreated() {
    String broken = BrokenFramework.class.getName();
    IllegalArgumentException e =
        assertThrows(
            IllegalArgumentException.class,
            () -> TestRun.detect(List.of("no.Such", broken, "com.novocode.junit.JUnitFramework"), loader));
    assertEquals(
        "cannot create framework " + broken + ": java.lang.IllegalStateException: missing dependency",
        e.getMessage());
  }

  @Test
  public void aNamedFrameworkMustBeOnTheClasspath() {
    IllegalArgumentException e =
        assertThrows(
            IllegalArgumentException.class, () -> TestRun.frameworks(List.of("no.Such"), loader));
    assertEquals("framework no.Such is not on the classpath", e.getMessage());
  }

  private static RunParams paramsWith(List<String> frameworkArgs, int parallelism) {
    return new RunParams(
        "app@jvm-3",
        List.of(),
        List.of(),
        List.of(),
        List.of(),
        List.of(),
        frameworkArgs,
        parallelism);
  }

  private static TaskDef taskDef(String suite) {
    Fingerprint fp =
        new SubclassFingerprint() {
          public boolean isModule() {
            return false;
          }

          public String superclassName() {
            return "java.lang.Object";
          }

          public boolean requireNoArgConstructor() {
            return true;
          }
        };
    return new TaskDef(suite, fp, false, new sbt.testing.Selector[] {new SuiteSelector()});
  }

  @Test
  public void forwardsFrameworkArgsAndRunsSuitesConcurrentlyWithBufferedLogs() {
    ByteArrayOutputStream raw = new ByteArrayOutputStream();
    PrintStream ps = new PrintStream(raw, true, StandardCharsets.UTF_8);
    Output out = new Output(ps, 1L, "app@jvm-3");
    AtomicReference<List<String>> capturedArgs = new AtomicReference<>();
    CountDownLatch bothStarted = new CountDownLatch(2);
    AtomicBoolean childRan = new AtomicBoolean(false);
    AtomicBoolean doneCalled = new AtomicBoolean(false);

    sbt.testing.Framework fake =
        new sbt.testing.Framework() {
          public String name() {
            return "fake";
          }

          public Fingerprint[] fingerprints() {
            return new Fingerprint[0];
          }

          public Runner runner(String[] args, String[] remoteArgs, ClassLoader testClassLoader) {
            capturedArgs.set(List.of(args));
            return new Runner() {
              public Task[] tasks(TaskDef[] taskDefs) {
                List<Task> tasks = new ArrayList<>();
                for (TaskDef td : taskDefs) {
                  tasks.add(
                      new Task() {
                        public String[] tags() {
                          return new String[0];
                        }

                        public Task[] execute(EventHandler handler, Logger[] loggers) {
                          String name = td.fullyQualifiedName();
                          loggers[0].info(name + "-line1");
                          bothStarted.countDown();
                          try {
                            assertTrue(bothStarted.await(5, TimeUnit.SECONDS));
                          } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                          }
                          loggers[0].info(name + "-line2");
                          if ("SuiteA".equals(name)) {
                            TaskDef childDef = TestRunTest.taskDef("SuiteA.Child");
                            return new Task[] {
                              new Task() {
                                public String[] tags() {
                                  return new String[0];
                                }

                                public Task[] execute(EventHandler h2, Logger[] l2) {
                                  childRan.set(true);
                                  l2[0].info("child-line");
                                  return new Task[0];
                                }

                                public TaskDef taskDef() {
                                  return childDef;
                                }
                              }
                            };
                          }
                          return new Task[0];
                        }

                        public TaskDef taskDef() {
                          return td;
                        }
                      });
                }
                return tasks.toArray(Task[]::new);
              }

              public String done() {
                doneCalled.set(true);
                return "";
              }

              public String[] remoteArgs() {
                return remoteArgs;
              }

              public String[] args() {
                return args;
              }
            };
          }
        };

    TestRun run = new TestRun(paramsWith(List.of("-o", "*fast*"), 2), List.of(fake), out, loader);
    run.runFramework(fake, List.of(taskDef("SuiteA"), taskDef("SuiteB")));

    assertEquals(List.of("-o", "*fast*"), capturedArgs.get());
    assertTrue("child task should execute under parallel pool", childRan.get());
    assertTrue("runner.done() should run", doneCalled.get());

    List<String> logMessages = new ArrayList<>();
    for (String line : raw.toString(StandardCharsets.UTF_8).split("\n")) {
      if (line.isBlank()) continue;
      @SuppressWarnings("unchecked")
      Map<String, Object> msg = (Map<String, Object>) Json.parse(line);
      if ("event".equals(msg.get("method"))) {
        @SuppressWarnings("unchecked")
        Map<String, Object> p = (Map<String, Object>) msg.get("params");
        if ("log".equals(p.get("t"))) {
          logMessages.add((String) p.get("message"));
        }
      }
    }
    int a1 = logMessages.indexOf("SuiteA-line1");
    int a2 = logMessages.indexOf("SuiteA-line2");
    int b1 = logMessages.indexOf("SuiteB-line1");
    int b2 = logMessages.indexOf("SuiteB-line2");
    assertTrue(a1 >= 0 && a2 == a1 + 1);
    assertTrue(b1 >= 0 && b2 == b1 + 1);
    assertTrue(logMessages.contains("child-line"));
  }

  @Test
  public void abortFlushesBuffersAndClosesEveryRunningSuite() throws Exception {
    ByteArrayOutputStream raw = new ByteArrayOutputStream();
    PrintStream ps = new PrintStream(raw, true, StandardCharsets.UTF_8);
    Output out = new Output(ps, 1L, "app@jvm-3");
    CountDownLatch bothRunning = new CountDownLatch(2);
    CountDownLatch release = new CountDownLatch(1);

    sbt.testing.Framework fake =
        new sbt.testing.Framework() {
          public String name() {
            return "fake";
          }

          public Fingerprint[] fingerprints() {
            return new Fingerprint[0];
          }

          public Runner runner(String[] args, String[] remoteArgs, ClassLoader testClassLoader) {
            return new Runner() {
              public Task[] tasks(TaskDef[] taskDefs) {
                List<Task> tasks = new ArrayList<>();
                for (TaskDef td : taskDefs) {
                  tasks.add(
                      new Task() {
                        public String[] tags() {
                          return new String[0];
                        }

                        public Task[] execute(EventHandler handler, Logger[] loggers) {
                          loggers[0].info("buffered-" + td.fullyQualifiedName());
                          bothRunning.countDown();
                          try {
                            release.await(5, TimeUnit.SECONDS);
                          } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                          }
                          return new Task[0];
                        }

                        public TaskDef taskDef() {
                          return td;
                        }
                      });
                }
                return tasks.toArray(Task[]::new);
              }

              public String done() {
                return "";
              }

              public String[] remoteArgs() {
                return remoteArgs;
              }

              public String[] args() {
                return args;
              }
            };
          }
        };

    TestRun run = new TestRun(paramsWith(List.of(), 2), List.of(fake), out, loader);
    Thread runnerThread =
        new Thread(() -> run.runFramework(fake, List.of(taskDef("Suite1"), taskDef("Suite2"))));
    runnerThread.start();
    assertTrue(bothRunning.await(5, TimeUnit.SECONDS));

    Map<String, Object> aborted = run.abort("parent went away");
    assertEquals("crashed", aborted.get("status"));
    assertEquals("parent went away", aborted.get("message"));
    release.countDown();
    runnerThread.join(5_000);
    assertFalse(runnerThread.isAlive());

    String jsonOut = raw.toString(StandardCharsets.UTF_8);
    assertTrue(jsonOut.contains("buffered-Suite1"));
    assertTrue(jsonOut.contains("buffered-Suite2"));
    assertTrue(jsonOut.contains("while suite Suite1 was running"));
    assertTrue(jsonOut.contains("while suite Suite2 was running"));

    List<String> endedSuites = new ArrayList<>();
    for (String line : jsonOut.split("\n")) {
      if (line.isBlank()) continue;
      @SuppressWarnings("unchecked")
      Map<String, Object> msg = (Map<String, Object>) Json.parse(line);
      if ("event".equals(msg.get("method"))) {
        @SuppressWarnings("unchecked")
        Map<String, Object> p = (Map<String, Object>) msg.get("params");
        if ("test.suite.end".equals(p.get("t"))) {
          endedSuites.add((String) p.get("suite"));
        }
      }
    }
    assertTrue("expected test.suite.end for Suite1, got " + endedSuites, endedSuites.contains("Suite1"));
    assertTrue("expected test.suite.end for Suite2, got " + endedSuites, endedSuites.contains("Suite2"));
  }

  @Test
  public void parallelSuiteFlushesTrailingPartialStdoutWithoutNewline() {
    ByteArrayOutputStream raw = new ByteArrayOutputStream();
    PrintStream ps = new PrintStream(raw, true, StandardCharsets.UTF_8);
    Output out = new Output(ps, 1L, "app@jvm-3");
    PrintStream prevOut = System.out;
    System.setOut(out.logStream("info"));
    try {
      sbt.testing.Framework fake =
          new sbt.testing.Framework() {
            public String name() {
              return "fake";
            }

            public Fingerprint[] fingerprints() {
              return new Fingerprint[0];
            }

            public Runner runner(String[] args, String[] remoteArgs, ClassLoader testClassLoader) {
              return new Runner() {
                public Task[] tasks(TaskDef[] taskDefs) {
                  List<Task> tasks = new ArrayList<>();
                  for (TaskDef td : taskDefs) {
                    tasks.add(
                        new Task() {
                          public String[] tags() {
                            return new String[0];
                          }

                          public Task[] execute(EventHandler handler, Logger[] loggers) {
                            System.out.print("partial-" + td.fullyQualifiedName());
                            return new Task[0];
                          }

                          public TaskDef taskDef() {
                            return td;
                          }
                        });
                  }
                  return tasks.toArray(Task[]::new);
                }

                public String done() {
                  return "";
                }

                public String[] remoteArgs() {
                  return new String[0];
                }

                public String[] args() {
                  return new String[0];
                }
              };
            }
          };

      TestRun run = new TestRun(paramsWith(List.of(), 2), List.of(fake), out, loader);
      run.runFramework(fake, List.of(taskDef("PartialSuite"), taskDef("OtherSuite")));
    } finally {
      System.setOut(prevOut);
    }

    int partialIdx = -1;
    int endIdx = -1;
    int idx = 0;
    for (String line : raw.toString(StandardCharsets.UTF_8).split("\n")) {
      if (line.isBlank()) continue;
      @SuppressWarnings("unchecked")
      Map<String, Object> msg = (Map<String, Object>) Json.parse(line);
      if ("event".equals(msg.get("method"))) {
        @SuppressWarnings("unchecked")
        Map<String, Object> p = (Map<String, Object>) msg.get("params");
        if ("log".equals(p.get("t")) && "partial-PartialSuite".equals(p.get("message"))) {
          partialIdx = idx;
        }
        if ("test.suite.end".equals(p.get("t")) && "PartialSuite".equals(p.get("suite"))) {
          endIdx = idx;
        }
      }
      idx++;
    }
    assertTrue("expected partial line to flush", partialIdx >= 0);
    assertTrue("expected partial line to flush before test.suite.end", partialIdx < endIdx);
  }

  @Test
  public void concurrentPartialLogWritesDoNotMergeAcrossThreads() throws Exception {
    ByteArrayOutputStream raw = new ByteArrayOutputStream();
    PrintStream ps = new PrintStream(raw, true, StandardCharsets.UTF_8);
    Output out = new Output(ps, 1L, "app@jvm-3");
    PrintStream stream = out.logStream("info");
    CountDownLatch started = new CountDownLatch(2);

    Thread t1 =
        new Thread(
            () -> {
              stream.print("alpha-");
              started.countDown();
              try {
                assertTrue(started.await(5, TimeUnit.SECONDS));
              } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
              }
              stream.println("end");
            });
    Thread t2 =
        new Thread(
            () -> {
              stream.print("beta-");
              started.countDown();
              try {
                assertTrue(started.await(5, TimeUnit.SECONDS));
              } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
              }
              stream.println("end");
            });
    t1.start();
    t2.start();
    t1.join(5_000);
    t2.join(5_000);
    stream.close();

    List<String> logMessages = new ArrayList<>();
    for (String line : raw.toString(StandardCharsets.UTF_8).split("\n")) {
      if (line.isBlank()) continue;
      @SuppressWarnings("unchecked")
      Map<String, Object> msg = (Map<String, Object>) Json.parse(line);
      if ("event".equals(msg.get("method"))) {
        @SuppressWarnings("unchecked")
        Map<String, Object> p = (Map<String, Object>) msg.get("params");
        if ("log".equals(p.get("t"))) {
          logMessages.add((String) p.get("message"));
        }
      }
    }
    assertTrue("expected alpha-end, got " + logMessages, logMessages.contains("alpha-end"));
    assertTrue("expected beta-end, got " + logMessages, logMessages.contains("beta-end"));
  }
}
