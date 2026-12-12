package weaverdemo

import cats.effect.IO
import scala.concurrent.duration.*
import weaver.{GlobalRead, IOSuite}

class FirstSuite(global: GlobalRead) extends IOSuite:
  override type Res = SharedState
  override def sharedResource = global.getOrFailR[SharedState]()

  test("passes with shared resource") { state =>
    IO.println("first-suite-ok").as(expect.eql(state.tag, "shared-ready"))
  }

  test("runs concurrently across suites") { state =>
    (state.latch.release *> state.latch.await).timeout(5.seconds).as(success)
  }

  test("fails with source location") { _ =>
    IO.pure(expect.eql(1 + 1, 3))
  }
