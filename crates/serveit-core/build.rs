//! Embeds the SQL files in `migrations/<backend>/` into the binary, in order.
//!
//! A schema change is a new file, `NNNN_what_it_does.sql`, numbered one higher than the last in
//! *both* `migrations/sqlite/` and `migrations/postgres/`. The numbering is checked here, so a gap,
//! a duplicate or a misnamed file fails the build instead of silently skipping a migration.

use std::fmt::Write as _;
use std::path::Path;

fn main() {
    let root = Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("migrations");
    let out = std::env::var("OUT_DIR").unwrap();
    println!("cargo:rerun-if-changed=migrations");
    for backend in ["sqlite", "postgres"] {
        let dir = root.join(backend);
        let mut files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
            .map(|e| e.unwrap().file_name().into_string().expect("migration file names must be UTF-8"))
            .filter(|n| n != "README.md")
            .collect();
        files.sort();
        let mut code = String::from("&[\n");
        for (i, name) in files.iter().enumerate() {
            let want = i + 1;
            let (num, rest) = name.split_once('_').unwrap_or(("", ""));
            let described = rest.strip_suffix(".sql").is_some_and(|d| {
                !d.is_empty() && d.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            });
            assert!(
                num.len() == 4 && num.parse::<usize>() == Ok(want) && described,
                "migrations/{backend}/{name}: expected the file number {want:04} (migrations are numbered 0001, 0002, ... \
                 with no gaps) followed by _a_lowercase_description.sql"
            );
            writeln!(code, "    include_str!({:?}),", dir.join(name).display().to_string()).unwrap();
        }
        code.push_str("]\n");
        std::fs::write(Path::new(&out).join(format!("{backend}_migrations.rs")), code).unwrap();
    }
}
