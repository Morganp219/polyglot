class Greeter
  def initialize(name) = @name = name

  def greet
    puts "Hello, #{@name}!"
  end
end

%w[Ada Grace].each { |n| Greeter.new(n).greet }
