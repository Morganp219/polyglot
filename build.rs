//! Bakes the grammar set at build time: bat's grammars (via two-face) plus the
//! ones in `assets/syntaxes`, which replace any bat grammar of the same name.
//! Doing this here keeps startup fast; relinking ~200 grammars takes ~250 ms.

use std::path::Path;

fn main() {
    let dir = Path::new("assets/syntaxes");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut builder = two_face::syntax::extra_newlines().into_builder();
    let mut entries: Vec<_> = std::fs::read_dir(dir).expect("assets/syntaxes").flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries.iter().filter(|p| p.extension().is_some_and(|e| e == "sublime-syntax")) {
        println!("cargo:rerun-if-changed={}", path.display());
        let text = std::fs::read_to_string(path).unwrap();
        let def = syntect::parsing::SyntaxDefinition::load_from_str(&text, true, None)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        builder.add(def); // later entries win name and extension lookups
    }
    let set = builder.build();
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("syntaxes.packdump");
    syntect::dumps::dump_to_uncompressed_file(&set, &out).unwrap();
}
