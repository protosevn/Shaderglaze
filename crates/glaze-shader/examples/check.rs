//! Compiles every preset under the given directories and reports failures.
//!
//! `cargo run --release -p glaze-shader --example check -- <dir>...`

use std::collections::BTreeMap;
use std::sync::Mutex;

use rayon::prelude::*;

fn main() {
    let roots: Vec<_> = std::env::args_os().skip(1).map(Into::into).collect();
    let library = glaze_shader::Library::scan(&roots);
    let failures = Mutex::new(BTreeMap::<String, Vec<String>>::new());
    let passes: usize = library
        .entries
        .par_iter()
        .map(|entry| match glaze_shader::compile_preset(&entry.path) {
            Ok(preset) => preset.passes.len(),
            Err(error) => {
                failures
                    .lock()
                    .unwrap()
                    .entry(error.to_string())
                    .or_default()
                    .push(format!("{}/{}", entry.category, entry.name));
                0
            }
        })
        .sum();

    let failures = failures.into_inner().unwrap();
    let failed: usize = failures.values().map(Vec::len).sum();
    for (error, presets) in &failures {
        println!(
            "{} preset(s), e.g. {}:\n  {error}",
            presets.len(),
            presets[0]
        );
    }
    println!(
        "{} of {} presets compiled ({passes} passes)",
        library.entries.len() - failed,
        library.entries.len()
    );
}
