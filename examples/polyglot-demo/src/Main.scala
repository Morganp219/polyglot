object Main extends App {
  val nums = (1 to 10).toList
  println(nums.filter(_ % 2 == 0).map(n => n * n).sum)
}
