package scpm.worker

import java.nio.file.{ Files, Path }
import java.util.concurrent.atomic.{ AtomicBoolean, AtomicReference }

class ZincJdkInvalidationSuite extends munit.FunSuite:
  private val tmpDir = FunFixture[Path](_ => Files.createTempDirectory("scpm-jdk-inv"), d => sbt.io.IO.delete(d.toFile))

  private def scalaLibraryJar: Path =
    Path.of(classOf[Option[?]].getProtectionDomain.getCodeSource.getLocation.toURI)

  test("jdkFeature reads JAVA_VERSION from release file and handles 1.8 and modern versions") {
    val dir = Files.createTempDirectory("scpm-rel")
    try
      val j25 = Files.createDirectory(dir.resolve("jdk25"))
      Files.writeString(j25.resolve("release"), "OS_NAME=\"Darwin\"\nJAVA_VERSION=\"25.0.5.1\"\n")
      assertEquals(ZincCompiler.jdkFeature(Some(j25.toString)), "25")

      val j8 = Files.createDirectory(dir.resolve("jdk8"))
      Files.writeString(j8.resolve("release"), "JAVA_VERSION=\"1.8.0_402\"\n")
      assertEquals(ZincCompiler.jdkFeature(Some(j8.toString)), "8")

      val missing = dir.resolve("missing")
      assertEquals(ZincCompiler.jdkFeature(Some(missing.toString)), Runtime.version().feature().toString)
      assertEquals(ZincCompiler.jdkFeature(None), Runtime.version().feature().toString)
    finally sbt.io.IO.delete(dir.toFile)
  }

  tmpDir.test("ZincCompiler invalidates a pure-Java target when the JDK feature version changes") { dir =>
    val srcDir = Files.createDirectories(dir.resolve("src/javalib"))
    val javaFile = Files.writeString(
      srcDir.resolve("Shout.java"),
      """package javalib;
        |public final class Shout {
        |  public static String shout(String s) { return s.toUpperCase(); }
        |}
        |""".stripMargin
    )
    val classesDir = dir.resolve("classes")
    val analysisFile = dir.resolve("analysis.zip")
    val lib = scalaLibraryJar.toString
    val params = CompileParams(
      target = "javalib@jvm#compile",
      scalaVersion = "3.9.0",
      scalaCompilerClasspath = List(lib),
      scalaLibraryClasspath = List(lib),
      compilerBridge = lib,
      sources = List(javaFile.toString),
      classesDir = classesDir.toString,
      analysisFile = analysisFile.toString,
      rootPaths = Map("WS" -> dir.toString)
    )
    val jdk = AtomicReference("27")
    val compiler = new ZincCompiler(_ => jdk.get())

    val first = compiler.compile(1L, params, AtomicBoolean(false), _ => ())
    assertEquals(first.status, CompileStatus.Ok, first)
    assert(!first.noop, first)
    assertEquals(first.compiledSources, 1)

    val second = compiler.compile(2L, params, AtomicBoolean(false), _ => ())
    assertEquals(second.status, CompileStatus.Ok, second)
    assert(second.noop, s"expected no-op with same JDK, got $second")

    jdk.set("25")
    val downgraded = compiler.compile(3L, params, AtomicBoolean(false), _ => ())
    assertEquals(downgraded.status, CompileStatus.Ok, downgraded)
    assert(!downgraded.noop, s"expected full recompile when JDK changed, got $downgraded")
    assertEquals(downgraded.compiledSources, 1)
  }
