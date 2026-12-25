//! Headless urgent creation. Derive the current private account identity, never copy an alarm.
//! Only the new reminder and its linked date alarm are in the atomic create.
use super::{
    date_components, details, field, more, now_millis, place_in_list, scheduled::Scheduled, share,
    Error, Result, ZoneClient, CONTAINER, ZONE,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

const FILE: &str = "UrgentPresentationAlarmsAsData";
const SUM: &str = "UrgentPresentationAlarmsChecksum";

// A private list names its creator, and Account/<creator> holds the
// per-account salt. Use the CloudKit name verbatim, including its underscore.
// No DSID, contact, caller input or previously created reminder is involved.
fn owner_of(list: &Value, name: &str) -> Result<String> {
    private(list, name)?;
    list.pointer("/created/userRecordName")
        .and_then(Value::as_str)
        .filter(|v| {
            v.len() == 33 && v.starts_with('_') && v[1..].bytes().all(|b| b.is_ascii_hexdigit())
        })
        .map(str::to_owned)
        .ok_or_else(|| Error::Refused("Missing private list owner.".into()))
}

fn person_id(account: &Value, owner: &str) -> Result<String> {
    if account["recordType"] != "Account"
        || account["recordName"] != format!("Account/{owner}")
        || account["created"]["userRecordName"] != owner
        || account["deleted"] == true
        || field::flag(account, "Deleted")
        || share::of(account).is_some()
    {
        return Err(Error::Conflict);
    }
    let salt = account
        .pointer("/fields/PersonIDSalt/value")
        .and_then(Value::as_str)
        .and_then(|v| STANDARD.decode(v).ok())
        .filter(|v| v.len() == 16)
        .ok_or_else(|| Error::Refused("Missing Reminders account metadata.".into()))?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&salt).map_err(|_| Error::Conflict)?;
    mac.update(owner.as_bytes());
    Ok(STANDARD.encode(mac.finalize().into_bytes()))
}

fn new_file(person: &str, now_ms: i64) -> Vec<u8> {
    let modified = (now_ms - 978_307_200_000) as f64 / 1000.0;
    json!({"minimumSupportedVersion":20251103,"account":[{"personID":person,"modifiedOn":modified,"isEnabled":true}]}).to_string().into_bytes()
}

async fn private_owner(client: &ZoneClient<'_>, list: &str) -> Result<String> {
    let record = client
        .lookup_record(ZONE, list)
        .await?
        .ok_or(Error::NotFound)?;
    owner_of(&record, list)
}

async fn verify_file(
    client: &ZoneClient<'_>,
    http: &reqwest::Client,
    name: &str,
    person: &str,
) -> Result<()> {
    let r = client
        .lookup_record(ZONE, name)
        .await?
        .ok_or(Error::Conflict)?;
    let url = r["fields"][FILE]["value"]["downloadURL"]
        .as_str()
        .ok_or(Error::Conflict)?;
    let response = http
        .get(url.replace("${f}", "urgent"))
        .send()
        .await?
        .error_for_status()?;
    let raw = crate::bounded::reply_within(response, 16384).await?;
    let data: Value = serde_json::from_str(&raw).map_err(|_| Error::Conflict)?;
    let Some([entry]) = data["account"].as_array().map(Vec::as_slice) else {
        return Err(Error::Conflict);
    };
    if entry["personID"] != person
        || !entry["modifiedOn"].is_number()
        || more::urgent_from_file(raw.as_bytes()) != Some(true)
        || r["fields"][SUM]["value"] != details::membership_checksum(raw.as_bytes())
    {
        return Err(Error::Conflict);
    }
    Ok(())
}

fn private(list: &Value, name: &str) -> Result<()> {
    if list["deleted"] == true
        || field::record_type(list).as_deref() != Some("List")
        || field::record_name(list).as_deref() != Some(name)
        || field::flag(list, "Deleted")
        || share::of(list).is_some()
    {
        return Err(Error::Refused(
            "Urgent alarms need a private iCloud list.".into(),
        ));
    }
    Ok(())
}

impl Scheduled<'_> {
    /// Create from account metadata, including in an empty private list.
    pub async fn create_urgent(
        &self,
        http: &reqwest::Client,
        root: &str,
        params: Vec<(String, String)>,
    ) -> Result<()> {
        if !self.urgent
            || self.title.trim().is_empty()
            || !self.record.starts_with("Reminder/")
            || !self.list.starts_with("List/")
        {
            return Err(Error::Refused("Invalid urgent reminder.".into()));
        }
        let client = ZoneClient::new(http, root, CONTAINER, params.clone());
        let owner = private_owner(&client, self.list).await?;
        let account = client
            .lookup_record(ZONE, &format!("Account/{owner}"))
            .await?
            .ok_or(Error::NotFound)?;
        let person = person_id(&account, &owner)?;
        if client.lookup_record(ZONE, self.record).await?.is_some() {
            self.verify(http, root, params).await?;
            return verify_file(&client, http, self.record, &person).await;
        }
        self.check_time()?;
        let bytes = new_file(&person, now_millis());
        // Follow the existing CloudKit asset writer's SHA-512 revision convention.
        // This is not a claim that Apple's native encoder uses the same digest.
        let sum = details::membership_checksum(&bytes);
        let receipt =
            details::upload_asset(http, root, &params, "Reminder", self.record, FILE, bytes)
                .await?;
        let body = self.urgent_body(&client, &sum, receipt)?;
        if private_owner(&client, self.list).await? != owner {
            return Err(Error::Conflict);
        }
        self.check_time()?;
        let reply = client.call("records/modify", &body).await?;
        check_reply(&body, &reply)?;
        self.verify(http, root, params).await?;
        verify_file(&client, http, self.record, &person).await?;
        let _ = place_in_list(&client, self.list, self.record, None).await;
        Ok(())
    }

    fn check_time(&self) -> Result<()> {
        if self.due % 60 != 0 {
            return Err(Error::Refused(
                "Urgent alarms require whole minutes.".into(),
            ));
        }
        if self.due <= jiff::Timestamp::now().as_second() {
            return Err(Error::Refused(
                "The requested urgent alarm time has passed.".into(),
            ));
        }
        Ok(())
    }

    fn urgent_body(&self, client: &ZoneClient<'_>, sum: &str, receipt: Value) -> Result<Value> {
        let zone = jiff::tz::TimeZone::system();
        let tz = zone.iana_name().unwrap_or("UTC");
        let stamp = now_millis();
        let id = || uuid::Uuid::new_v4().to_string().to_uppercase();
        let alarm = id();
        let trigger = id();
        let alarm_name = format!("Alarm/{alarm}");
        let integer = |v: i64| json!({"type":"NUMBER_INT64","value":v});
        let string = |s: &str| json!({"type":"STRING","value":s});
        let mut fields = json!({
            "TitleDocument":{"type":"ENCRYPTED_BYTES","value":crate::ckdocument::text_to_base64(self.title.trim())},
            "List":client.reference_to(ZONE,self.list),
            "CreationDate":{"type":"TIMESTAMP","value":stamp},
            "LastModifiedDate":{"type":"TIMESTAMP","value":stamp},
            "Completed":integer(0),"Deleted":integer(0),"AllDay":integer(0),
            "DueDate":{"type":"TIMESTAMP","value":self.due.saturating_mul(1000)},
            "TimeZone":string(tz),"Flagged":integer(i64::from(self.flagged)),
            "AlarmIDs":{"type":"STRING_LIST","value":[alarm]},
            FILE:{"type":"ASSETID","value":receipt},
            SUM:{"type":"STRING","isEncrypted":true,"value":sum}
        });
        crate::cloudkit::stamp_tokens(&mut fields, None);
        let create = |name: &str, kind: &str, fields: Value| json!({"operationType":"create","record":{"recordName":name,"recordType":kind,"fields":fields}});
        let alarm_fields = json!({"AlarmUID":string(&alarm),"TriggerID":string(&trigger),
            "Reminder":client.reference_to(ZONE,self.record),"Deleted":integer(0),"Imported":integer(0)});
        let trigger_fields = json!({"Alarm":client.reference_to(ZONE,&alarm_name),
            "DateComponentsData":{"type":"BYTES","value":date_components(self.due,tz)?},
            "Type":string("Date"),"Deleted":integer(0),"Imported":integer(0)});
        Ok(
            json!({"zoneID":client.zone_id(ZONE),"atomic":true,"operations":[
                create(self.record,"Reminder",fields),
                create(&alarm_name,"Alarm",alarm_fields),
                create(&format!("AlarmTrigger/{trigger}"),"AlarmTrigger",trigger_fields)
            ]}),
        )
    }
}

fn check_reply(body: &Value, reply: &Value) -> Result<()> {
    let records = reply["records"].as_array().ok_or(Error::Conflict)?;
    if records.len() != 3
        || !body["operations"].as_array().is_some_and(|ops| {
            ops.iter().all(|op| {
                records.iter().any(|r| {
                    r["recordName"] == op["record"]["recordName"]
                        && r.get("serverErrorCode").is_none()
                        && r.get("reason").is_none()
                })
            })
        })
    {
        return Err(Error::Conflict);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use wiremock::{
        matchers::{method, path, path_regex},
        Mock, MockServer, Request, ResponseTemplate,
    };
    fn wanted() -> Scheduled<'static> {
        Scheduled {
            record: "Reminder/new",
            list: "List/one",
            title: "Call",
            due: 2_100_000_000,
            urgent: true,
            flagged: true,
        }
    }
    const OWNER: &str = "_0123456789abcdef0123456789abcdef";
    const PERSON: &str = "RSrF9nPS9eEKJlhDHas3EREj2O9nwis6t2Q5W0M650A=";
    fn account() -> Value {
        json!({"recordName":format!("Account/{OWNER}"),"recordType":"Account","recordChangeTag":"a","created":{"userRecordName":OWNER},"fields":{"PersonIDSalt":{"type":"ENCRYPTED_BYTES","value":STANDARD.encode([0u8;16])}}})
    }
    fn list() -> Value {
        json!({"recordName":"List/one","recordType":"List","recordChangeTag":"a","created":{"userRecordName":OWNER},"fields":{"ReminderIDs":{"value":"[]"}}})
    }

    #[test]
    fn account_only_identity_and_apple_time() {
        assert_eq!(owner_of(&list(), "List/one").unwrap(), OWNER);
        assert_eq!(person_id(&account(), OWNER).unwrap(), PERSON);
        let file = new_file(PERSON, 978_307_201_250);
        let decoded: Value = serde_json::from_slice(&file).unwrap();
        assert_eq!(
            decoded,
            json!({"minimumSupportedVersion":20251103,"account":[{"personID":PERSON,"isEnabled":true,"modifiedOn":1.25}]})
        );
        assert_ne!(file, new_file(PERSON, 978_307_201_251));
    }

    #[test]
    fn invalid_owner_or_account_is_not_a_template() {
        let mut l = list();
        assert!(owner_of(&l, "List/two").is_err());
        l["share"] = json!({"recordName":"Share/x"});
        assert!(owner_of(&l, "List/one").is_err());
        for bad in [Value::Null, json!(""), json!("not-base64"), json!("YQ==")] {
            let mut a = account();
            a["fields"]["PersonIDSalt"]["value"] = bad;
            assert!(person_id(&a, OWNER).is_err());
        }
        let mut a = account();
        a["created"]["userRecordName"] = json!("someone else");
        assert!(person_id(&a, OWNER).is_err());
    }

    #[test]
    fn incomplete_or_refused_batch_is_not_success() {
        let http = reqwest::Client::new();
        let client = ZoneClient::new(&http, "http://localhost", CONTAINER, vec![]);
        let body = wanted()
            .urgent_body(&client, "sum", json!({"receipt":"ok"}))
            .unwrap();
        let mut reply = json!({"records":body["operations"].as_array().unwrap().iter().map(|op|op["record"].clone()).collect::<Vec<_>>()});
        assert!(check_reply(&body, &reply).is_ok());
        reply["records"][2]["serverErrorCode"] = json!("CONFLICT");
        assert!(check_reply(&body, &reply).is_err());
        reply["records"].as_array_mut().unwrap().pop();
        assert!(check_reply(&body, &reply).is_err());
    }

    #[tokio::test]
    async fn empty_list_atomic_upload_readback_and_retry() {
        for scenario in ["ok", "missing_salt", "wrong_person", "disabled"] {
            let active = scenario != "missing_salt";
            let server = MockServer::start().await;
            let root = server.uri();
            let asset = format!("{root}/asset");
            let mut a = account();
            if !active {
                a["fields"] = Value::Null;
            }
            let db = Arc::new(Mutex::new(vec![list(), a]));
            let uploaded = Arc::new(Mutex::new(String::new()));
            let read = db.clone();
            Mock::given(path_regex(r".*/records/lookup$"))
                .respond_with(move |req: &Request| {
                    let data = req.body_json::<Value>().unwrap();
                    let db = read.lock().unwrap();
                    let found = db
                        .iter()
                        .find(|r| r["recordName"] == data["records"][0]["recordName"]);
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"records":found.into_iter().collect::<Vec<_>>()}))
                })
                .mount(&server)
                .await;
            let download = uploaded.clone();
            Mock::given(method("GET"))
                .and(path("/asset"))
                .respond_with(move |_: &Request| {
                    let raw = download.lock().unwrap().clone();
                    let mut v: Value = serde_json::from_str(&raw).unwrap();
                    match scenario {
                        "wrong_person" => v["account"][0]["personID"] = json!("other"),
                        "disabled" => v["account"][0]["isEnabled"] = json!(false),
                        _ => return ResponseTemplate::new(200).set_body_string(raw),
                    }
                    ResponseTemplate::new(200).set_body_json(v)
                })
                .mount(&server)
                .await;
            Mock::given(path_regex(r".*/assets/upload$"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"tokens":[{"url":format!("{root}/upload")}]})),
                )
                .expect(u64::from(active))
                .mount(&server)
                .await;
            let upload = uploaded.clone();
            Mock::given(path("/upload"))
                .respond_with(move |req: &Request| {
                    let text = String::from_utf8_lossy(&req.body);
                    let file = text
                        .split("\r\n\r\n")
                        .nth(1)
                        .unwrap()
                        .split("\r\n")
                        .next()
                        .unwrap();
                    let v: Value = serde_json::from_str(file).unwrap();
                    assert_eq!(v["account"][0]["personID"], PERSON);
                    assert_eq!(v["account"][0]["isEnabled"], true);
                    *upload.lock().unwrap() = file.to_owned();
                    ResponseTemplate::new(200).set_body_json(
                        json!({"singleFile":{"receipt":"received","size":file.len()}}),
                    )
                })
                .expect(u64::from(active))
                .mount(&server)
                .await;
            Mock::given(path_regex(r".*/records/modify$"))
                .respond_with(move |req: &Request| {
                    let body = req.body_json::<Value>().unwrap();
                    assert_eq!(body["atomic"], true);
                    let mut records = vec![];
                    for op in body["operations"].as_array().unwrap() {
                        assert_eq!(op["operationType"], "create");
                        let mut rec = op["record"].clone();
                        rec["recordChangeTag"] = json!("c");
                        if rec["recordType"] == "Reminder" {
                            assert_eq!(
                                rec["fields"][SUM]["value"],
                                details::membership_checksum(uploaded.lock().unwrap().as_bytes())
                            );
                            assert_eq!(rec["fields"][SUM]["isEncrypted"], true);
                            assert_eq!(rec["fields"][FILE]["value"]["receipt"], "received");
                            rec["fields"][FILE]["value"]["downloadURL"] = json!(asset);
                        }
                        records.push(rec);
                    }
                    assert_eq!(records.len(), 3);
                    let mut stored = db.lock().unwrap();
                    stored[0]["fields"]["ReminderIDs"]["value"] = json!("[\"new\"]");
                    stored.extend(records.clone());
                    ResponseTemplate::new(200).set_body_json(json!({"records":records}))
                })
                .expect(u64::from(active))
                .mount(&server)
                .await;
            let http = reqwest::Client::new();
            let w = wanted();
            for _ in 0..2 {
                let result = w.create_urgent(&http, &root, vec![]).await;
                assert_eq!(result.is_ok(), scenario == "ok", "{scenario}: {result:?}");
            }
            server.verify().await;
        }
    }
}
