//! Generate/check the machine CLI update request and audit receipt schemas.
use aq_server::machine_cli::{CliUpdateReceipt, CliUpdateRequest};
fn main() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol/machine-cli/v1");
    for (name, schema) in [
        ("request", schemars::schema_for!(CliUpdateRequest)),
        ("receipt", schemars::schema_for!(CliUpdateReceipt)),
    ] {
        let path = root.join(format!("{name}.schema.json"));
        let bytes = format!("{}\n", serde_json::to_string_pretty(&schema).unwrap());
        if std::env::args().any(|s| s == "--check") {
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                bytes,
                "schema drift"
            );
        } else {
            std::fs::write(path, bytes).unwrap();
        }
    }
}
