// Recompile when the embedded admin SPA appears or changes (rust-embed with
// `allow_missing` does not track a folder that did not exist).
fn main() {
    println!("cargo:rerun-if-changed=../../apps/admin/dist");
}
