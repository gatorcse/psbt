package weaverdemo

import cats.effect.{IO, Resource}
import cats.effect.std.CountDownLatch
import weaver.{GlobalResource, GlobalWrite}

final case class SharedState(tag: String, latch: CountDownLatch[IO])

object SharedResources extends GlobalResource:
  override def sharedResources(global: GlobalWrite): Resource[IO, Unit] =
    for
      latch <- Resource.eval(CountDownLatch[IO](2))
      _ <- Resource.make(IO.unit)(_ => IO.println("global resource released"))
      _ <- global.putR(SharedState("shared-ready", latch))
    yield ()
