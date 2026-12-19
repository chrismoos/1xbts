use cdma_common::lac::InfoRecordList;
use cdma_common::lac::paging_messages::InformationRecord;

use crate::typed::{MsInformationRecord, MsInformationRecords};

/// The A1 element for a record list, or `None` when the list is empty
/// because the element cannot hold zero records.
pub fn ms_information_records(list: &InfoRecordList) -> Option<MsInformationRecords> {
    (!list.is_empty()).then(|| MsInformationRecords {
        records: list
            .iter()
            .map(|record| MsInformationRecord {
                record_type: record.record_type,
                content: record.data.clone(),
            })
            .collect(),
    })
}

pub fn info_record_list(records: &MsInformationRecords) -> InfoRecordList {
    InfoRecordList(
        records
            .records
            .iter()
            .map(|record| InformationRecord {
                record_type: record.record_type,
                data: record.content.clone(),
            })
            .collect(),
    )
}
