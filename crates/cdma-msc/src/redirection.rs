use cdma_common::lac::paging_messages::RedirectionTarget;
use serde::{Deserialize, Serialize};

/// Redirects mobiles with an IMSI outside the home prefixes to another
/// system when they register or originate (A.S0014-D 3.8.1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RedirectRoamersConfig {
    pub enabled: bool,
    /// IMSI prefixes, usually MCC and MNC, of mobiles that are not redirected.
    pub home_imsi_prefixes: Vec<String>,
    pub return_if_fail: bool,
    pub target: RedirectionTarget,
}

impl RedirectRoamersConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if self.home_imsi_prefixes.is_empty() {
            return Err("redirect_roamers.home_imsi_prefixes must not be empty".into());
        }
        self.target
            .record()
            .to_parts()
            .map(|_| ())
            .map_err(|error| format!("redirect_roamers.target: {error}"))
    }

    /// The redirection for `imsi`, or `None` when it is a home mobile or the
    /// policy is off.
    pub fn redirection_for(
        &self,
        imsi: &str,
        esn: Option<u32>,
        protocol_revision: Option<u8>,
    ) -> Option<cdma_ios::ServiceRedirectionMessage> {
        if !self.enabled
            || self.home_imsi_prefixes.is_empty()
            || self
                .home_imsi_prefixes
                .iter()
                .any(|prefix| imsi.starts_with(prefix.as_str()))
        {
            return None;
        }
        let (record_type, record) = self.target.record().to_parts().ok()?;
        Some(cdma_ios::ServiceRedirectionMessage {
            redirection_record: cdma_ios::Is2000RedirectionRecord {
                record_type,
                record,
            },
            info: cdma_ios::ServiceRedirectionInfo {
                return_if_fail: self.return_if_fail,
                ..Default::default()
            },
            mobile_identity: cdma_ios::MobileIdentity::Imsi(imsi.to_string()),
            mobile_identity_esn: esn.map(cdma_ios::MobileIdentity::Esn),
            protocol_revision,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RedirectRoamersConfig {
        RedirectRoamersConfig {
            enabled: true,
            home_imsi_prefixes: vec!["310260".into()],
            return_if_fail: true,
            target: RedirectionTarget {
                band_class: 1,
                expected_sid: 0,
                expected_nid: 65535,
                channels: vec![75],
            },
        }
    }

    #[test]
    fn only_mobiles_outside_the_home_prefixes_are_redirected() {
        let policy = policy();
        policy.validate().unwrap();
        assert!(
            policy
                .redirection_for("310260000000001", None, None)
                .is_none()
        );
        let msg = policy
            .redirection_for("311480000000001", Some(0x8000_0001), Some(6))
            .unwrap();
        assert_eq!(msg.redirection_record.record_type, 2);
        assert!(msg.info.return_if_fail);
        assert!(msg.encode().is_ok());
        let off = RedirectRoamersConfig {
            enabled: false,
            ..policy
        };
        assert!(off.redirection_for("311480000000001", None, None).is_none());
    }
}
