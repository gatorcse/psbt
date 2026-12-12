package weaverdemo

import cats.effect.IO
import scala.concurrent.duration.*
import weaver.{GlobalRead, IOSuite}

class SecondSuite(global: GlobalRead) extends IOSuite:
  override type Res = SharedState
  override def sharedResource = global.getOrFailR[SharedState]()

  test("uses shared resource independently") { state =>
    IO.println("second-suite-ok").as(expect.eql(state.tag, "shared-ready"))
  }

  test("coordinates with first suite") { state =>
    (state.latch.release *> state.latch.await).timeout(5.seconds).as(success)
  }
