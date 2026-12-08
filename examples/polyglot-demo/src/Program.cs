using System;
using System.Linq;

var words = new[] { "editor", "code", "monaco" };
foreach (var w in words.OrderBy(w => w.Length))
{
    Console.WriteLine($"{w} has {w.Length} letters");
}
