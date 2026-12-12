package scpm.testrunner;

import java.io.ByteArrayOutputStream;
import java.io.OutputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/** Writes protocol messages as JSON lines to the real stdout. Safe to call from any thread. */
final class Output {
  record LogEntry(String level, String message) {}

  static final class LogBuffer {
    private final List<LogEntry> entries = new ArrayList<>();

    synchronized void add(String level, String message) {
      entries.add(new LogEntry(level, message));
    }

    synchronized List<LogEntry> drain() {
      if (entries.isEmpty()) return List.of();
      List<LogEntry> copy = List.copyOf(entries);
      entries.clear();
      return copy;
    }
  }

  private final PrintStream out;
  private final long requestId;
  private final String target;
  private final ThreadLocal<LogBuffer> threadBuffer = new ThreadLocal<>();
  private final Set<LineLogger> lineLoggers = ConcurrentHashMap.newKeySet();

  Output(PrintStream out, long requestId, String target) {
    this.out = out;
    this.requestId = requestId;
    this.target = target;
  }

  void bindThreadBuffer(LogBuffer buf) {
    threadBuffer.set(buf);
  }

  void unbindThreadBuffer() {
    threadBuffer.remove();
  }

  /** Flushes any trailing partial line written on the current thread while its buffer is bound. */
  void flushCurrentThreadLines() {
    for (LineLogger logger : lineLoggers) {
      logger.flushCurrentThread();
    }
  }

  /** A new event of type {@code t}, with {@code requestId} and {@code target} filled in. */
  Map<String, Object> newEvent(String t) {
    Map<String, Object> e = new LinkedHashMap<>();
    e.put("t", t);
    e.put("requestId", requestId);
    e.put("target", target);
    return e;
  }

  void event(Map<String, Object> event) {
    Map<String, Object> msg = new LinkedHashMap<>();
    msg.put("method", "event");
    msg.put("params", event);
    write(msg);
  }

  void log(String level, String message) {
    event(logEvent(level, message));
  }

  void flushLogs(LogBuffer buf) {
    List<LogEntry> entries = buf.drain();
    if (entries.isEmpty()) return;
    List<String> lines = new ArrayList<>(entries.size());
    for (LogEntry entry : entries) {
      Map<String, Object> msg = new LinkedHashMap<>();
      msg.put("method", "event");
      msg.put("params", logEvent(entry.level(), entry.message()));
      lines.add(Json.write(msg));
    }
    synchronized (out) {
      for (String line : lines) {
        out.print(line + "\n");
      }
      out.flush();
    }
  }

  private Map<String, Object> logEvent(String level, String message) {
    Map<String, Object> e = newEvent("log");
    e.put("level", level);
    e.put("message", message);
    return e;
  }

  void result(Map<String, Object> result) {
    Map<String, Object> msg = new LinkedHashMap<>();
    msg.put("id", requestId);
    msg.put("result", result);
    write(msg);
  }

  static void error(PrintStream out, Object id, String code, String message) {
    Map<String, Object> error = new LinkedHashMap<>();
    error.put("code", code);
    error.put("message", message);
    Map<String, Object> msg = new LinkedHashMap<>();
    msg.put("id", id);
    msg.put("error", error);
    synchronized (out) {
      out.print(Json.write(msg) + "\n");
      out.flush();
    }
  }

  private void write(Map<String, Object> msg) {
    String line = Json.write(msg) + "\n";
    synchronized (out) {
      out.print(line);
      out.flush();
    }
  }

  /** A stream that turns every line written to it into a {@code log} event. */
  PrintStream logStream(String level) {
    LineLogger logger = new LineLogger(level);
    lineLoggers.add(logger);
    return new PrintStream(logger, true, StandardCharsets.UTF_8);
  }

  private final class LineLogger extends OutputStream {
    private final String level;
    private final Set<ByteArrayOutputStream> buffers = ConcurrentHashMap.newKeySet();
    private final ThreadLocal<ByteArrayOutputStream> line =
        ThreadLocal.withInitial(
            () -> {
              ByteArrayOutputStream buf = new ByteArrayOutputStream();
              buffers.add(buf);
              return buf;
            });

    LineLogger(String level) {
      this.level = level;
    }

    @Override
    public void write(int b) {
      ByteArrayOutputStream buf = line.get();
      synchronized (buf) {
        if (b == '\n') emitLine(buf);
        else buf.write(b);
      }
    }

    @Override
    public void write(byte[] bytes, int off, int len) {
      ByteArrayOutputStream buf = line.get();
      synchronized (buf) {
        for (int i = off; i < off + len; i++) {
          if (bytes[i] == '\n') emitLine(buf);
          else buf.write(bytes[i]);
        }
      }
    }

    void flushCurrentThread() {
      ByteArrayOutputStream buf = line.get();
      synchronized (buf) {
        if (buf.size() > 0) emitLine(buf);
      }
      line.remove();
      buffers.remove(buf);
    }

    /** Emits any trailing partial lines across threads. */
    @Override
    public void close() {
      for (ByteArrayOutputStream buf : buffers) {
        synchronized (buf) {
          if (buf.size() > 0) emitLine(buf);
        }
      }
    }

    private void emitLine(ByteArrayOutputStream buf) {
      String text = buf.toString(StandardCharsets.UTF_8);
      buf.reset();
      String cleanText = text.endsWith("\r") ? text.substring(0, text.length() - 1) : text;
      LogBuffer threadBuf = threadBuffer.get();
      if (threadBuf != null) {
        threadBuf.add(level, cleanText);
      } else {
        log(level, cleanText);
      }
    }
  }
}
