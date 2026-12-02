fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure()
        .generate_default_stubs(true)
        .enum_attribute(
            ".management.v1.ManagementEvent.body",
            "#[allow(clippy::large_enum_variant)]",
        )
        .compile_protos(&["../../proto/mgmt/v1/service.proto"], &["../../proto"])?;
    Ok(())
}
