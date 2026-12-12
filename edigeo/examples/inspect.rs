//! Résume le contenu d'archives EDIGEO : objets par type, erreurs de conversion.
//!
//! ```sh
//! cargo run --release -p edigeo --example inspect -- chemin/vers/archives
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn collect(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            collect(&entry, out);
        }
    } else if path.to_string_lossy().ends_with(".tar.bz2") {
        out.push(path.to_path_buf());
    }
}

fn main() {
    let mut archives = Vec::new();
    for arg in std::env::args().skip(1) {
        collect(Path::new(&arg), &mut archives);
    }
    if archives.is_empty() {
        eprintln!("usage : inspect <archive.tar.bz2 | répertoire>...");
        std::process::exit(2);
    }

    let started = std::time::Instant::now();
    let mut by_type: BTreeMap<String, usize> = BTreeMap::new();
    let mut projections: BTreeMap<u32, usize> = BTreeMap::new();
    let mut failed = 0;
    let mut errors = 0;

    for archive in &archives {
        match edigeo::parse(archive) {
            Ok(result) => {
                *projections.entry(result.projection.epsg).or_default() += 1;
                for (feature_type, features) in &result.features {
                    *by_type.entry(feature_type.clone()).or_default() += features.len();
                }
                for error in &result.errors {
                    errors += 1;
                    println!("{} : {error}", archive.display());
                }
            }
            Err(error) => {
                failed += 1;
                println!("{} : ÉCHEC : {error}", archive.display());
            }
        }
    }

    println!("\n{} archives en {:.1?}", archives.len(), started.elapsed());
    println!("projections (EPSG → archives) : {projections:?}");
    for (feature_type, count) in &by_type {
        println!("{count:>10}  {feature_type}");
    }
    println!("{:>10}  objets", by_type.values().sum::<usize>());
    println!("{errors:>10}  dont sans géométrie exploitable");
    println!("{failed:>10}  archives illisibles");
}
