//! Local docdb schema generation. Process one bounded input at a time, before
//! opening its output so invalid schemas leave existing bindings intact.

use playbit::{docdb_schema, engine::Result};
use std::{fs, path::Path};

pub fn generate(arguments: &[String]) -> Result<()> {
    if arguments.is_empty() {
        return Err(crate::usage_error("expected pb schema-gen SCHEMA.pbdoc-schema..."));
    }
    for argument in arguments {
        let path = Path::new(argument);
        docdb_schema::check_path(path)
            .map_err(|error| crate::usage_error(format!("{}: {error}", path.display())))?;
        generate_file(path).map_err(|error| format!("schema {}: {error}", path.display()))?;
    }
    Ok(())
}

fn generate_file(path: &Path) -> Result<()> {
    let schema = docdb_schema::decode(&docdb_schema::read(path)?)?;
    let output = docdb_schema::generate_rust(&schema);
    let output_path = path.with_extension("rs");
    fs::write(&output_path, output)
        .map_err(|error| format!("write {}: {error}", output_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_each_requested_schema() {
        // Exercise multiple paths, including spaces, with the library's schema.
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = include_str!("../../../../docdb/types.pbdoc-schema");
        let paths: Vec<_> = ["first.pbdoc-schema", "second schema.PBDOC-SCHEMA"]
            .iter()
            .map(|name| directory.path().join(name))
            .collect();
        for path in &paths {
            fs::write(path, source).expect("schema");
        }
        let arguments: Vec<_> = paths.iter().map(|path| path.display().to_string()).collect();
        generate(&arguments).expect("generate bindings");
        let expected = docdb_schema::generate_rust(
            &docdb_schema::decode(source.as_bytes()).expect("valid schema"),
        );
        for path in paths {
            assert_eq!(fs::read_to_string(path.with_extension("rs")).expect("bindings"), expected);
        }
    }

    #[test]
    fn reports_errors_and_preserves_bindings_for_invalid_input() {
        // Invalid input must fail before replacing an existing generated file.
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("types.pbdoc-schema");
        let arguments = [path.display().to_string()];
        assert!(generate(&[]).is_err());
        assert!(generate(&["types.rs".into()]).is_err());
        assert!(generate(&arguments).is_err());
        fs::write(path.with_extension("rs"), "preserved").expect("existing bindings");
        for input in ["{", "{}", "[{}]"] {
            fs::write(&path, input).expect("invalid schema");
            assert!(generate(&arguments).is_err());
            assert_eq!(
                fs::read_to_string(path.with_extension("rs")).expect("bindings"),
                "preserved"
            );
        }
        fs::File::create(&path)
            .expect("schema")
            .set_len(docdb_schema::MAX_BYTES as u64 + 1)
            .expect("oversize");
        assert!(generate(&arguments).is_err());
        fs::write(&path, "[]").expect("valid schema");
        fs::remove_file(path.with_extension("rs")).expect("remove bindings");
        fs::create_dir(path.with_extension("rs")).expect("unwritable output");
        assert!(generate(&arguments).is_err());
    }
}
