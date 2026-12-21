package hello

@main def run(): Unit =
  val message: String = Greeting.greet("scpk")
  println(message)
