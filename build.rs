fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure()
        // Also generate the service used by controlled admission tests.
        .build_server(true)
        .protoc_arg("--experimental_allow_proto3_optional")
        .compile(&["proto/nauthz.proto"], &["proto"])?;
    Ok(())
}
