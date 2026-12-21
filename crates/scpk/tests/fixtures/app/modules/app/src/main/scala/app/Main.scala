package app

@main def Main(args: String*): Unit =
  val greeting = javalib.Shout.shout(util.Greeting.hello(args.toList))
  println(greeting)
