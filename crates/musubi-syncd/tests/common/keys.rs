//! The node's API as a tenant's application uses it.

use musubi_testkit::harness::Api;
use serde_json::Value;

use super::until;

/// The node's API with the tenant's keys.
pub struct Keys<'a> {
    pub api: &'a Api,
    pub admin: &'a str,
    pub read: &'a str,
}

impl Keys<'_> {
    pub async fn get(&self, path: &str) -> Value {
        let call = self.api.call("GET", path, Some(self.read), None).await;
        let (s, v) = call.expect("call");
        assert_eq!(s, 200, "{path}: {v}");
        v
    }

    /// Posts a mutation and returns once it is accepted.
    pub async fn post_now(&self, key: &str, body: &Value) -> (u16, Value) {
        let url = format!("{}/v1/mutations", self.api.base);
        let r = self.api.http.post(url).bearer_auth(self.admin);
        let r = r.header("Idempotency-Key", key).json(body).send().await;
        let r = r.expect("send");
        (r.status().as_u16(), r.json().await.expect("json"))
    }

    /// The id of the first collection of `kind`, once discovered.
    pub async fn collection(&self, kind: &str) -> String {
        until(kind, async || {
            let v = self.get("/v1/collections").await;
            let all = v["collections"].as_array()?;
            let c = all.iter().find(|c| c["remote"]["kind"] == kind)?;
            Some(c["id"].as_str()?.to_owned())
        })
        .await
    }

    /// Posts a mutation and waits for its deliveries.
    pub async fn post(&self, key: &str, body: &Value) -> (u16, Value) {
        let url = format!("{}/v1/mutations?wait=all&timeout_ms=20000", self.api.base);
        let r = self.api.http.post(url).bearer_auth(self.admin);
        let r = r.header("Idempotency-Key", key).json(body).send().await;
        let r = r.expect("send");
        (r.status().as_u16(), r.json().await.expect("json"))
    }

    /// The entity of `kind` with `uid` once synced, with its id.
    pub async fn entity(&self, kind: &str, uid: &str) -> (String, Value) {
        until(uid, async || {
            let v = self.get(&format!("/v1/entities?kind={kind}")).await;
            let all = v["entities"].as_array()?;
            let e = all.iter().find(|e| e["canonical"]["uid"] == uid)?;
            let id = e["id"].as_str()?.to_owned();
            Some((id.clone(), self.get(&format!("/v1/entities/{id}")).await))
        })
        .await
    }
}
