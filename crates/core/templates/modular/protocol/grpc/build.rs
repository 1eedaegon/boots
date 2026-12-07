fn main() -> Result<(), Box<dyn std::error::Error>> {
    const PROTO: &str = "proto/service.proto";
    println!("cargo:rerun-if-changed={PROTO}");
    let mut config = prost_build::Config::new();
    config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    tonic_prost_build::configure().compile_with_config(config, &[PROTO], &["proto"])?;
    Ok(())
}
