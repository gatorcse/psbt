package scpm.testrunner;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertThrows;
import static org.junit.Assert.assertTrue;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;
import org.junit.Test;

public class RunParamsTest {
  @SuppressWarnings("unchecked")
  private static Map<String, Object> fixture(String name) throws IOException {
    try (var in = RunParamsTest.class.getResourceAsStream("/" + name + ".json")) {
      return (Map<String, Object>) Json.parse(new String(in.readAllBytes(), StandardCharsets.UTF_8));
    }
  }

  @SuppressWarnings("unchecked")
  private static RunParams decode(Map<String, Object> request, String method) {
    assertEquals(method, request.get("method"));
    return RunParams.fromJson((Map<String, Object>) request.get("params"));
  }

  @Test
  public void sharedRequestsAndResponsesMatchRust() throws IOException {
    RunParams run = decode(fixture("run"), "run");
    assertEquals("core@jvm-3", run.target());
    assertEquals(List.of("/tests"), run.testClassesDirs());
    assertEquals(List.of("*Suite"), run.filters());
    assertEquals(List.of("adds numbers"), run.testNames());
    assertEquals(List.of("-o", "*fast*"), run.frameworkArgs());
    assertEquals(Integer.MAX_VALUE, run.parallelism());
    assertTrue(run.frameworks().isEmpty());

    var request = fixture("discover");
    RunParams discover = decode(request, "discover");
    assertEquals(1, discover.parallelism());
    assertTrue(discover.frameworkArgs().isEmpty());
    assertTrue(discover.filters().isEmpty());
    var bytes = new ByteArrayOutputStream();
    try (var stream = new PrintStream(bytes, true, StandardCharsets.UTF_8)) {
      var out = new Output(stream, (Long) request.get("id"), discover.target());
      out.result(new TestRun(discover, List.of(), out, getClass().getClassLoader()).discover());
      assertEquals(fixture("discovered"), Json.parse(bytes.toString(StandardCharsets.UTF_8)));

      bytes.reset();
      var invalid = fixture("invalid");
      var error = assertThrows(IllegalArgumentException.class, () -> decode(invalid, "run"));
      Output.error(stream, invalid.get("id"), "bad_request", error.getMessage());
      assertEquals(fixture("error"), Json.parse(bytes.toString(StandardCharsets.UTF_8)));
    }
  }

  @Test
  public void globsMatchWholeNames() {
    assertTrue(RunParams.glob("a.b.*Suite").matcher("a.b.FooSuite").matches());
    assertFalse(RunParams.glob("a.b.*Suite").matcher("a.bc.FooSuite").matches());
    assertTrue(RunParams.glob("*Spec?").matcher("x.MySpec2").matches());
    assertFalse(RunParams.glob("Foo").matcher("a.Foo").matches());
  }

  @Test
  public void optionalListsDefaultToEmpty() {
    RunParams params = RunParams.fromJson(Map.of("target", "t", "testClassesDirs", List.of("/c")));
    assertEquals(List.of("/c"), params.testClassesDirs());
    assertEquals(List.of(), params.frameworks());
    assertEquals(List.of(), params.frameworkArgs());
    assertEquals(1, params.parallelism());
    assertTrue(params.selects("anything.AtAll"));
  }

  @Test
  public void parsesFrameworkArgsAndParallelism() {
    RunParams params =
        RunParams.fromJson(
            Map.of(
                "target",
                "t",
                "testClassesDirs",
                List.of("/c"),
                "frameworkArgs",
                List.of("-o", "*fast*"),
                "parallelism",
                4L));
    assertEquals(List.of("-o", "*fast*"), params.frameworkArgs());
    assertEquals(4, params.parallelism());
  }

  @Test
  public void clampsOversizedParallelismToIntMax() {
    RunParams params =
        RunParams.fromJson(
            Map.of("target", "t", "testClassesDirs", List.of("/c"), "parallelism", 3_000_000_000L));
    assertEquals(Integer.MAX_VALUE, params.parallelism());
  }

  @Test
  public void rejectsInvalidParallelism() {
    assertThrows(
        IllegalArgumentException.class,
        () ->
            RunParams.fromJson(
                Map.of("target", "t", "testClassesDirs", List.of("/c"), "parallelism", 0L)));
    assertThrows(
        IllegalArgumentException.class,
        () ->
            RunParams.fromJson(
                Map.of("target", "t", "testClassesDirs", List.of("/c"), "parallelism", -2L)));
    assertThrows(
        IllegalArgumentException.class,
        () ->
            RunParams.fromJson(
                Map.of("target", "t", "testClassesDirs", List.of("/c"), "parallelism", "2")));
  }

  @Test
  public void filtersSelectClasses() {
    RunParams params =
        RunParams.fromJson(
            Map.of("target", "t", "testClassesDirs", List.of(), "filters", List.of("*.FastSuite")));
    assertTrue(params.selects("a.FastSuite"));
    assertFalse(params.selects("a.SlowSuite"));
  }

  @Test
  public void onlyAFilterWithoutWildcardsNamesASuite() {
    RunParams params =
        RunParams.fromJson(
            Map.of(
                "target", "t", "testClassesDirs", List.of(), "filters", List.of("a.Exact", "*.Glob")));
    assertTrue(params.names("a.Exact"));
    assertFalse(params.names("a.Glob"));
    assertFalse(params.names("b.Exact"));
  }

  @Test
  public void rejectsMissingFields() {
    assertThrows(IllegalArgumentException.class, () -> RunParams.fromJson(Map.of("target", "t")));
  }
}
