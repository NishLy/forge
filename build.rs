// `proto/api.proto` is the CRI runtime.v1 API (k8s.io/cri-api, as shipped in the k8s-cri crate), compiled with
// protox so no `protoc` is needed. Only the `cri` feature compiles it.
fn main() {
    #[cfg(feature = "cri")]
    {
        println!("cargo:rerun-if-changed=proto/api.proto");
        let fds = protox::compile(["proto/api.proto"], ["proto"]).expect("parse proto/api.proto");
        tonic_prost_build::configure()
            .type_attribute(".", "#[derive(serde::Serialize, serde::Deserialize)]")
            .generate_default_stubs(true)
            .compile_fds(fds)
            .expect("generate CRI code");
    }
}
