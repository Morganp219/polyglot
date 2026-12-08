protocol Shape { var area: Double { get } }

struct Circle: Shape {
    let r: Double
    var area: Double { .pi * r * r }
}

let shapes: [Shape] = [Circle(r: 1), Circle(r: 2.5)]
print(shapes.map(\.area).reduce(0, +))
