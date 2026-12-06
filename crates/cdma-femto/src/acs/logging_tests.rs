use super::*;
use std::cell::RefCell;
use std::sync::Once;

const INVALID_PARAMETER_VALUE: &str = "9007";

thread_local! {
    static CAPTURED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

struct TestLogger;

impl log::Log for TestLogger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        CAPTURED.with(|messages| messages.borrow_mut().push(record.args().to_string()));
    }

    fn flush(&self) {}
}

#[test]
fn gps_values_are_redacted_in_logs_but_remain_available_for_status() {
    static LOGGER: TestLogger = TestLogger;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        log::set_logger(&LOGGER).unwrap();
        log::set_max_level(log::LevelFilter::Debug);
    });
    CAPTURED.with(|messages| messages.borrow_mut().clear());
    let coordinates = [
        (
            "InternetGatewayDevice.X_0005B9_GPSStatus.GPSLatitude",
            "+4000.300000",
        ),
        (
            "InternetGatewayDevice.X_0005B9_GPSStatus.GPSLongitude",
            "-07500.600000",
        ),
        (
            "InternetGatewayDevice.X_0005B9_aGPSConfig.aGPSReferenceLatitude",
            "+40.005000",
        ),
        (
            "InternetGatewayDevice.X_0005B9_aGPSConfig.aGPSReferenceLongitude",
            "-75.010000",
        ),
    ];
    let parameters = coordinates
        .iter()
        .copied()
        .chain([
            ("InternetGatewayDevice.X_0005B9_GPSStatus.GPSGotFix", "1"),
            ("InternetGatewayDevice.X_0005B9_GPSStatus.TimingGood", "1"),
        ])
        .map(|(name, value)| ParameterValue {
            name: name.to_string(),
            value: value.to_string(),
            xsi_type: "xsd:string".to_string(),
        })
        .collect::<Vec<_>>();
    for parameter in &parameters {
        log_outgoing(
            Some("test"),
            &AcsAction::Respond(Box::new(CwmpMessage::SetParameterValues(
                cdma_cwmp::SetParameterValues {
                    parameter_list: vec![parameter.clone()],
                    parameter_key: String::new(),
                },
            ))),
        );
    }
    let mut session = AcsSession::new();
    session.advance(
        &CwmpMessage::Inform(cdma_cwmp::Inform {
            parameter_list: parameters.clone(),
            ..Default::default()
        }),
        &[],
        &[],
        &[],
        &[],
        false,
        true,
    );
    session.phase = AcsPhase::StatusQuerySent;
    session.advance(
        &CwmpMessage::GetParameterValuesResponse(cdma_cwmp::GetParameterValuesResponse {
            parameters: parameters.clone(),
        }),
        &[],
        &[],
        &[],
        &[],
        false,
        true,
    );
    let invalid_coordinates = [
        ParameterValue {
            name: "InternetGatewayDevice.X_0005B9_GPSStatus.GPSLatitude".into(),
            value: "+9900.123456".into(),
            xsi_type: "xsd:string".into(),
        },
        ParameterValue {
            name: "InternetGatewayDevice.X_0005B9_GPSStatus.GPSLongitude".into(),
            value: "-19900.654321".into(),
            xsi_type: "xsd:string".into(),
        },
    ];
    assert!(
        session
            .resolve_timezone_name(
                "InternetGatewayDevice.X_0005B9_GPSStatus.GPSLatitude",
                "InternetGatewayDevice.X_0005B9_GPSStatus.GPSLongitude",
                &invalid_coordinates
            )
            .is_none()
    );
    let fault_text = format!("Rejected {} at {}", coordinates[0].1, coordinates[1].1);
    session.advance(
        &CwmpMessage::Fault(cdma_cwmp::Fault {
            fault_code: INVALID_PARAMETER_VALUE.into(),
            fault_string: fault_text.clone(),
            parameter_faults: vec![cdma_cwmp::ParameterFault {
                parameter_name: coordinates[0].0.into(),
                fault_code: INVALID_PARAMETER_VALUE.into(),
                fault_string: fault_text,
            }],
            ..Default::default()
        }),
        &[],
        &[],
        &[],
        &[],
        false,
        true,
    );
    let output = CAPTURED.with(|messages| messages.borrow().join("\n"));
    for (name, value) in coordinates {
        assert!(!output.contains(value), "{name} appeared in logs");
        assert!(output.contains(&format!("{}={REDACTED_LOG_VALUE}", leaf_name(name))));
    }
    for parameter in &invalid_coordinates {
        assert!(!output.contains(&parameter.value));
    }
    assert!(output.contains("GPS position did not resolve to a timezone"));
    assert!(output.contains("GPSGotFix=1"));
    assert!(output.contains("TimingGood=1"));
    let status = parameters
        .iter()
        .filter(|parameter| !is_sensitive_parameter(&parameter.name))
        .collect::<Vec<_>>();
    for (name, value) in coordinates {
        assert!(
            status
                .iter()
                .any(|parameter| parameter.name == name && parameter.value == value)
        );
    }
}
