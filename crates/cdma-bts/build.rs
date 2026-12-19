fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure()
        .boxed(".bsc.v1.DecodedSms.bearer")
        .build_server(true)
        .build_client(false)
        .compile_protos(
            &[
                "../../proto/bsc/v1/service.proto",
                "../../proto/bts_management/v1/service.proto",
            ],
            &["../../proto"],
        )?;
    Ok(())
}
