void main() {
  final names = ['Ada', 'Grace', 'Linus'];
  for (final n in names.where((n) => n.length > 3)) {
    print('Hi $n');
  }
}
