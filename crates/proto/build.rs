// Compiles proto/lab.proto with protox (pure Rust), so no protoc is needed.
fn main() {
    println!("cargo:rerun-if-changed=proto/lab.proto");
    let fds = protox::compile(["lab.proto"], ["proto"]).expect("compiling proto/lab.proto");
    tonic_prost_build::configure().compile_fds(fds).expect("generating code");
}
