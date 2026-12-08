data class User(val name: String, val age: Int)

fun main() {
    val users = listOf(User("Ada", 36), User("Linus", 28))
    users.filter { it.age > 30 }.forEach { println("${it.name} is ${it.age}") }
}
