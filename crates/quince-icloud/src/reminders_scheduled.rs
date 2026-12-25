//! Confirmation of a newly scheduled reminder. A due date, or even an asset
//! reference, is not enough to conclude that a native alert was scheduled.
use super::{
    alarm_from_record, field, more, reminder_from_record, trigger_from_record, Error, Result,
    ZoneClient, CONTAINER, ZONE,
};
use serde_json::Value;

/// What the caller asked to schedule, in absolute seconds.
pub struct Scheduled<'a> {
    pub record: &'a str,
    pub list: &'a str,
    pub title: &'a str,
    pub due: i64,
    pub urgent: bool,
    pub flagged: bool,
}

impl Scheduled<'_> {
    fn alarm_name(&self, record: &Value) -> Option<String> {
        let reminder = reminder_from_record(record)?;
        if field::record_type(record).as_deref() != Some("Reminder")
            || reminder.guid != self.record
            || reminder.list_guid != self.list
            || field::document_text(record, "TitleDocument").as_deref() != Some(self.title.trim())
            || reminder.completed_at.is_some()
            || reminder.flagged != self.flagged
            || reminder.all_day
            || reminder.due_at != Some(self.due)
        {
            return None;
        }
        let [id] = record
            .pointer("/fields/AlarmIDs/value")?
            .as_array()?
            .as_slice()
        else {
            return None;
        };
        let id = id.as_str().filter(|s| !s.is_empty())?;
        Some(format!("Alarm/{id}"))
    }

    fn trigger_name(&self, name: &str, alarm: &Value) -> Option<String> {
        let parsed = alarm_from_record(alarm)?;
        if field::record_type(alarm).as_deref() != Some("Alarm")
            || field::record_name(alarm).as_deref() != Some(name)
            || field::flag(alarm, "Deleted")
            || parsed.reminder_guid != self.record
            || parsed.acknowledged_at.is_some()
            || parsed.trigger_id.is_empty()
        {
            return None;
        }
        Some(format!("AlarmTrigger/{}", parsed.trigger_id))
    }

    fn fires(&self, alarm: &str, name: &str, trigger: &Value) -> bool {
        field::record_type(trigger).as_deref() == Some("AlarmTrigger")
            && field::record_name(trigger).as_deref() == Some(name)
            && !field::flag(trigger, "Deleted")
            && field::reference(trigger, "Alarm").as_deref() == Some(alarm)
            && trigger_from_record(trigger).is_some_and(|t| t.fires_at == self.due)
    }

    /// Read all three records back. Never silently downgrade an urgent alarm.
    /// Confirmation concerns CloudKit, not delivery to any particular device.
    pub async fn verify(
        &self,
        http: &reqwest::Client,
        root: &str,
        params: Vec<(String, String)>,
    ) -> Result<()> {
        let client = ZoneClient::new(http, root, CONTAINER, params.clone());
        let reminder = client
            .lookup_record(ZONE, self.record)
            .await?
            .ok_or(Error::Conflict)?;
        let alarm = self.alarm_name(&reminder).ok_or(Error::Conflict)?;
        let record = client
            .lookup_record(ZONE, &alarm)
            .await?
            .ok_or(Error::Conflict)?;
        let trigger = self.trigger_name(&alarm, &record).ok_or(Error::Conflict)?;
        let record = client
            .lookup_record(ZONE, &trigger)
            .await?
            .ok_or(Error::Conflict)?;
        if !self.fires(&alarm, &trigger, &record) {
            return Err(Error::Conflict);
        }
        let check_file = self.urgent
            || reminder
                .pointer("/fields/UrgentPresentationAlarmsAsData/value")
                .is_some_and(|v| !v.is_null());
        if check_file
            && more::urgent_cloudkit(http, root, params, self.record).await? != Some(self.urgent)
        {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wanted() -> Scheduled<'static> {
        Scheduled {
            record: "Reminder/r",
            list: "List/l",
            title: "Call",
            due: 1_789_382_400,
            urgent: true,
            flagged: false,
        }
    }

    #[test]
    fn deleted_reminder_or_acknowledged_alarm_cannot_confirm_delivery() {
        let w = wanted();
        let mut record = json!({"recordType":"Reminder","recordName":w.record,"fields":{
            "List":{"value":{"recordName":w.list}},
            "TitleDocument":{"value":crate::ckdocument::text_to_base64(w.title)},
            "DueDate":{"value":w.due * 1000},"TimeZone":{"value":"UTC"},
            "AlarmIDs":{"value":["a"]}
        }});
        assert_eq!(w.alarm_name(&record).as_deref(), Some("Alarm/a"));
        record["fields"]["Deleted"] = json!({"value":1});
        assert!(w.alarm_name(&record).is_none());

        let mut alarm = json!({"recordType":"Alarm","recordName":"Alarm/a","fields":{
            "Reminder":{"value":{"recordName":w.record}}, "TriggerID":{"value":"t"}
        }});
        assert!(w.trigger_name("Alarm/a", &alarm).is_some());
        alarm["fields"]["AcknowledgedDate"] = json!({"value":w.due * 1000});
        assert!(w.trigger_name("Alarm/a", &alarm).is_none());
    }

    #[test]
    fn due_date_alone_is_not_an_alert() {
        let w = wanted();
        let mut record = json!({"recordType":"Reminder","recordName":w.record,"fields":{
            "List":{"value":{"recordName":w.list}},
            "TitleDocument":{"value":crate::ckdocument::text_to_base64("Call")},
            "DueDate":{"value":w.due * 1000},"TimeZone":{"value":"America/Argentina/Buenos_Aires"}
        }});
        assert!(w.alarm_name(&record).is_none());
        record["fields"]["AlarmIDs"] = json!({"value":["a"]});
        assert_eq!(w.alarm_name(&record).as_deref(), Some("Alarm/a"));
        record["fields"]["AlarmIDs"]["value"] = json!(["a", "b"]);
        assert!(w.alarm_name(&record).is_none());
        record["fields"]["AlarmIDs"]["value"] = json!(["a"]);
        record["fields"]["List"]["value"]["recordName"] = json!("List/other");
        assert!(w.alarm_name(&record).is_none());
    }

    #[tokio::test]
    async fn verify_checks_file_contents_not_just_presence() {
        use wiremock::{
            matchers::{body_partial_json, method, path},
            Mock, MockServer, ResponseTemplate,
        };
        for enabled in [false, true] {
            let server = MockServer::start().await;
            let root = server.uri();
            let mut w = wanted();
            for (name, kind, fields) in [
                (
                    w.record,
                    "Reminder",
                    json!({
                        "List":{"value":{"recordName":w.list}},
                        "TitleDocument":{"value":crate::ckdocument::text_to_base64(w.title)},
                        "DueDate":{"value":w.due*1000}, "TimeZone":{"value":"UTC"},
                        "AlarmIDs":{"value":["a"]},
                        "UrgentPresentationAlarmsAsData":{"value":{"downloadURL":format!("{root}/asset")}}
                    }),
                ),
                (
                    "Alarm/a",
                    "Alarm",
                    json!({
                        "Reminder":{"value":{"recordName":w.record}}, "TriggerID":{"value":"t"}
                    }),
                ),
                (
                    "AlarmTrigger/t",
                    "AlarmTrigger",
                    json!({
                        "Alarm":{"value":{"recordName":"Alarm/a"}}, "Type":{"value":"Date"},
                        "DateComponentsData":{"value":super::super::date_components(w.due,"UTC").unwrap()}
                    }),
                ),
            ] {
                Mock::given(method("POST"))
                    .and(body_partial_json(json!({"records":[{"recordName":name}]})))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({"records":[{
                        "recordName":name, "recordType":kind, "recordChangeTag":"v1","fields":fields
                    }]})))
                    .mount(&server)
                    .await;
            }
            Mock::given(method("GET"))
                .and(path("/asset"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"account":[{"isEnabled":enabled}]})),
                )
                .mount(&server)
                .await;
            let client = reqwest::Client::new();
            for urgent in [false, true] {
                w.urgent = urgent;
                assert_eq!(
                    w.verify(&client, &root, vec![]).await.is_ok(),
                    urgent == enabled
                );
            }
        }
    }

    #[test]
    fn alert_must_be_live_and_linked_in_both_directions() {
        let w = wanted();
        let mut alarm = json!({"recordType":"Alarm","recordName":"Alarm/a","fields":{
            "Reminder":{"value":{"recordName":w.record}}, "TriggerID":{"value":"t"}
        }});
        assert_eq!(
            w.trigger_name("Alarm/a", &alarm).as_deref(),
            Some("AlarmTrigger/t")
        );
        alarm["fields"]["Deleted"] = json!({"value":1});
        assert!(w.trigger_name("Alarm/a", &alarm).is_none());
        let zone = "America/Argentina/Buenos_Aires";
        let mut trigger = json!({"recordType":"AlarmTrigger","recordName":"AlarmTrigger/t","fields":{
            "Alarm":{"value":{"recordName":"Alarm/a"}}, "Type":{"value":"Date"},
            "DateComponentsData":{"value":super::super::date_components(w.due,zone).unwrap()}
        }});
        assert!(w.fires("Alarm/a", "AlarmTrigger/t", &trigger));
        assert!(!w.fires("Alarm/b", "AlarmTrigger/t", &trigger));
        trigger["fields"]["DateComponentsData"]["value"] =
            json!(super::super::date_components(w.due + 60, zone).unwrap());
        assert!(!w.fires("Alarm/a", "AlarmTrigger/t", &trigger));
    }
}
