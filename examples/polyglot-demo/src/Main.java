import java.util.List;
import java.util.stream.Collectors;

public class Main {
    record Point(int x, int y) {}

    public static void main(String[] args) {
        List<Point> pts = List.of(new Point(1, 2), new Point(3, 4));
        String s = pts.stream().map(p -> p.x() + "," + p.y()).collect(Collectors.joining(" "));
        System.out.println(s);
    }
}
