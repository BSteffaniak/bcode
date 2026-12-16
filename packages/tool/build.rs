//! Generate the tool contract from its BPDL declaration.

fn main() {
    let schema_path = "bpdl/tool.bpdl";
    println!("cargo:rerun-if-changed={schema_path}");
    let source = std::fs::read_to_string(schema_path).expect("read tool contract");
    let schema = bmux_plugin_schema::compile(&source).expect("compile tool contract");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    // A browser build reads and writes tool values but never hosts or calls
    // tool services, so it gets the contract's data types without the plugin
    // SDK (which needs a native runtime).
    let generated = if browser_target() {
        bmux_plugin_schema::codegen_rust::emit_types(&schema, &Default::default())
    } else {
        with_service_packages(bmux_plugin_schema::codegen_rust::emit(&schema), [&schema])
    };
    std::fs::write(output.join("tool.rs"), generated).expect("write generated tool contract");
}

fn browser_target() -> bool {
    std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|arch| arch == "wasm32")
}

/// Append `SERVICE_PACKAGES` to the generated module: the contract's lowered BPDL
/// packages (its own first, then its imports) without documentation, from which a
/// plugin manifest declares the schema JSON callers are bridged through.
fn with_service_packages<'a>(
    mut generated: String,
    schemas: impl IntoIterator<Item = &'a bmux_plugin_schema::ast::Schema>,
) -> String {
    fn without_docs(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                for (key, field) in fields.iter_mut() {
                    if key == "docs" {
                        *field = serde_json::Value::Array(Vec::new());
                    } else {
                        without_docs(field);
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(without_docs),
            _ => {}
        }
    }
    let packages: Vec<_> = schemas
        .into_iter()
        .map(bmux_plugin_schema::ir::lower)
        .collect();
    let mut packages = serde_json::to_value(packages).expect("lowered contract serializes");
    without_docs(&mut packages);
    generated.push_str(&format!(
        "\n/// The contract's lowered BPDL packages, its own first, without documentation.\n\
         pub const SERVICE_PACKAGES: &str = {:?};\n",
        packages.to_string()
    ));
    generated
}
