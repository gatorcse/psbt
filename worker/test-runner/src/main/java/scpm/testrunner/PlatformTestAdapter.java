package scpm.testrunner;

import java.io.File;
import java.io.IOException;
import java.lang.reflect.Constructor;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import sbt.testing.Framework;

/**
 * Bridges Scala.js ({@code scalajs-sbt-test-adapter}) and Scala Native ({@code test-runner})
 * test adapters into {@link TestRun} via an isolated {@link URLClassLoader} that shares only
 * {@code sbt.testing.*} with the plain-Java test runner.
 */
final class PlatformTestAdapter implements AutoCloseable {
  private final URLClassLoader loader;
  private final Object adapter;

  private PlatformTestAdapter(URLClassLoader loader, Object adapter) {
    this.loader = loader;
    this.adapter = adapter;
  }

  static PlatformTestAdapter open(RunParams params, ClassLoader hostLoader) {
    List<String> cp = params.adapterClasspath();
    if (cp.isEmpty()) {
      throw new IllegalArgumentException("adapterClasspath is required for platform " + params.platform());
    }
    URL[] urls = new URL[cp.size()];
    try {
      for (int i = 0; i < cp.size(); i++) {
        urls[i] = Path.of(cp.get(i)).toUri().toURL();
      }
    } catch (Exception e) {
      throw new IllegalArgumentException("invalid adapterClasspath entry: " + e.getMessage(), e);
    }

    URLClassLoader loader = new URLClassLoader(urls, new SbtTestingParentLoader(hostLoader));
    try {
      Object adapter =
          switch (params.platform()) {
            case "js" -> createJsAdapter(loader, params);
            case "native" -> createNativeAdapter(loader, params);
            default -> throw new IllegalArgumentException("unsupported test platform: " + params.platform());
          };
      return new PlatformTestAdapter(loader, adapter);
    } catch (Throwable t) {
      try {
        loader.close();
      } catch (IOException ignored) {
      }
      Throwable root = unwrap(t);
      if (root instanceof IllegalArgumentException iae) throw iae;
      throw new IllegalStateException(
          "cannot initialize " + params.platform() + " test adapter: " + root.getMessage(), root);
    }
  }

  private static Object createJsAdapter(ClassLoader loader, RunParams params) throws Exception {
    if (params.jsFile() == null || params.jsFile().isEmpty()) {
      throw new IllegalArgumentException("'jsFile' is required for platform js");
    }
    Path jsPath = Path.of(params.jsFile());

    // NodeJSEnv.Config()
    Class<?> nodeConfigCls = cls(loader, "org.scalajs.jsenv.nodejs.NodeJSEnv$Config");
    Object nodeConfig =
        invokeCompanion(loader, "org.scalajs.jsenv.nodejs.NodeJSEnv$Config", "apply", new Class<?>[0]);
    if (params.nodeExecutable() != null && !params.nodeExecutable().isEmpty()) {
      nodeConfig = nodeConfigCls.getMethod("withExecutable", String.class).invoke(nodeConfig, params.nodeExecutable());
    }
    Class<?> nodeEnvCls = cls(loader, "org.scalajs.jsenv.nodejs.NodeJSEnv");
    Object jsEnv = nodeEnvCls.getConstructor(nodeConfigCls).newInstance(nodeConfig);

    // Input
    String inputClassName =
        switch (params.jsModuleKind()) {
          case "commonjs" -> "org.scalajs.jsenv.Input$CommonJSModule";
          case "esmodule" -> "org.scalajs.jsenv.Input$ESModule";
          default -> "org.scalajs.jsenv.Input$Script";
        };
    Object input = invokeCompanion(loader, inputClassName, "apply", new Class<?>[] {Path.class}, jsPath);
    Object inputsSeq = scalaList(loader, List.of(input));

    // Logger & TestAdapter.Config
    Class<?> levelCls = cls(loader, "org.scalajs.logging.Level");
    Object warnLevel = module(loader, "org.scalajs.logging.Level$Warn$");
    Object logger = cls(loader, "org.scalajs.logging.ScalaConsoleLogger").getConstructor(levelCls).newInstance(warnLevel);

    Class<?> adapterConfigCls = cls(loader, "org.scalajs.testing.adapter.TestAdapter$Config");
    Object adapterConfig =
        invokeCompanion(loader, "org.scalajs.testing.adapter.TestAdapter$Config", "apply", new Class<?>[0]);
    Class<?> loggerCls = cls(loader, "org.scalajs.logging.Logger");
    adapterConfig = adapterConfigCls.getMethod("withLogger", loggerCls).invoke(adapterConfig, logger);

    // new TestAdapter(jsEnv, inputsSeq, adapterConfig)
    Class<?> jsEnvCls = cls(loader, "org.scalajs.jsenv.JSEnv");
    Class<?> seqCls = cls(loader, "scala.collection.immutable.Seq");
    Class<?> adapterCls = cls(loader, "org.scalajs.testing.adapter.TestAdapter");
    return adapterCls.getConstructor(jsEnvCls, seqCls, adapterConfigCls).newInstance(jsEnv, inputsSeq, adapterConfig);
  }

  private static Object createNativeAdapter(ClassLoader loader, RunParams params) throws Exception {
    if (params.nativeBinary() == null || params.nativeBinary().isEmpty()) {
      throw new IllegalArgumentException("'nativeBinary' is required for platform native");
    }
    Class<?> configCls = cls(loader, "scala.scalanative.testinterface.adapter.TestAdapter$Config");
    Object config =
        invokeCompanion(
            loader, "scala.scalanative.testinterface.adapter.TestAdapter$Config", "apply", new Class<?>[0]);
    config = configCls.getMethod("withBinaryFile", File.class).invoke(config, new File(params.nativeBinary()));

    Class<?> loggerCls = cls(loader, "scala.scalanative.build.Logger");
    Object logger = invokeCompanion(loader, "scala.scalanative.build.Logger", "default", new Class<?>[0]);
    config = configCls.getMethod("withLogger", loggerCls).invoke(config, logger);

    Class<?> adapterCls = cls(loader, "scala.scalanative.testinterface.adapter.TestAdapter");
    return adapterCls.getConstructor(configCls).newInstance(config);
  }

  List<Framework> loadFrameworks(List<String> requested) {
    List<String> names = requested.isEmpty() ? TestRun.KNOWN_FRAMEWORKS : requested;
    try {
      List<Object> groups = new ArrayList<>(names.size());
      for (String name : names) {
        groups.add(scalaList(loader, List.of(name)));
      }
      Object scalaGroups = scalaList(loader, groups);
      Class<?> listCls = cls(loader, "scala.collection.immutable.List");
      Object result = adapter.getClass().getMethod("loadFrameworks", listCls).invoke(adapter, scalaGroups);

      List<Object> options = scalaIterableToList(result);
      List<Framework> loaded = new ArrayList<>();
      for (int i = 0; i < options.size(); i++) {
        Object opt = options.get(i);
        boolean defined = (Boolean) opt.getClass().getMethod("isDefined").invoke(opt);
        if (defined) {
          loaded.add((Framework) opt.getClass().getMethod("get").invoke(opt));
        } else if (!requested.isEmpty()) {
          throw new IllegalArgumentException("framework " + names.get(i) + " is not on the classpath");
        }
      }
      return loaded;
    } catch (IllegalArgumentException e) {
      throw e;
    } catch (Throwable t) {
      Throwable root = unwrap(t);
      throw new IllegalStateException("failed to load test frameworks: " + root.getMessage(), root);
    }
  }

  @Override
  public void close() {
    try {
      adapter.getClass().getMethod("close").invoke(adapter);
    } catch (Throwable ignored) {
    }
    try {
      loader.close();
    } catch (IOException ignored) {
    }
  }

  private static Class<?> cls(ClassLoader loader, String name) throws ClassNotFoundException {
    return Class.forName(name, true, loader);
  }

  private static Object module(ClassLoader loader, String name) throws Exception {
    return cls(loader, name).getField("MODULE$").get(null);
  }

  private static Object invokeCompanion(
      ClassLoader loader, String className, String methodName, Class<?>[] paramTypes, Object... args)
      throws Exception {
    try {
      Object companion = module(loader, className + "$");
      return companion.getClass().getMethod(methodName, paramTypes).invoke(companion, args);
    } catch (ClassNotFoundException | NoSuchFieldException | NoSuchMethodException e) {
      return cls(loader, className).getMethod(methodName, paramTypes).invoke(null, args);
    }
  }

  private static Object scalaList(ClassLoader loader, List<?> items) throws Exception {
    Object list = module(loader, "scala.collection.immutable.Nil$");
    Class<?> consCls = cls(loader, "scala.collection.immutable.$colon$colon");
    Class<?> listCls = cls(loader, "scala.collection.immutable.List");
    Constructor<?> ctor = consCls.getConstructor(Object.class, listCls);
    for (int i = items.size() - 1; i >= 0; i--) {
      list = ctor.newInstance(items.get(i), list);
    }
    return list;
  }

  private static List<Object> scalaIterableToList(Object iterable) throws Exception {
    Object it = iterable.getClass().getMethod("iterator").invoke(iterable);
    Method hasNext = it.getClass().getMethod("hasNext");
    Method next = it.getClass().getMethod("next");
    List<Object> out = new ArrayList<>();
    while ((Boolean) hasNext.invoke(it)) {
      out.add(next.invoke(it));
    }
    return out;
  }

  private static Throwable unwrap(Throwable t) {
    while (t instanceof InvocationTargetException ite && ite.getCause() != null) {
      t = ite.getCause();
    }
    return t;
  }

  private static final class SbtTestingParentLoader extends ClassLoader {
    private final ClassLoader host;

    SbtTestingParentLoader(ClassLoader host) {
      super("scpm-sbt-testing", ClassLoader.getPlatformClassLoader());
      this.host = host;
    }

    @Override
    protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
      if (name.startsWith("sbt.testing.")) {
        return host.loadClass(name);
      }
      return super.loadClass(name, resolve);
    }
  }
}
