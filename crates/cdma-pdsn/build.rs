fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure()
        .boxed(".bsc.v1.DecodedSms.bearer")
        .build_server(false)
        .enum_attribute(
            ".management.v1.ManagementEvent.body",
            "#[allow(clippy::large_enum_variant)]",
        )
        .compile_protos(&["../../proto/mgmt/v1/service.proto"], &["../../proto"])?;
    Ok(())
}
