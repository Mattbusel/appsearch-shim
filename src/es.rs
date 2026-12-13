//! Minimal Elasticsearch / OpenSearch HTTP client.
use serde_json::Value;

#[derive(Clone)]
pub struct Es {
    http: reqwest::Client,
    base: String,
    auth: Option<String>,
}

impl Es {
    pub fn new(base: &str, auth: Option<String>) -> Self {
        Es { http: reqwest::Client::new(), base: base.trim_end_matches('/').to_string(), auth }
    }

    fn req(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut r = self.http.request(m, format!("{}{}", self.base, path));
        if let Some(a) = &self.auth {
            r = r.header("Authorization", a);
        }
        r
    }

    pub async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
        let mut r = self.req(method, path);
        if let Some(b) = body {
            r = r.json(b);
        }
        let resp = r.send().await.map_err(|e| format!("backend unreachable: {e}"))?;
        let st = resp.status().as_u16();
        let txt = resp.text().await.map_err(|e| e.to_string())?;
        let v = if txt.is_empty() { Value::Null } else { serde_json::from_str(&txt).unwrap_or(Value::String(txt)) };
        Ok((st, v))
    }

    pub async fn bulk(&self, ndjson: String) -> Result<Value, String> {
        let resp = self
            .req("POST", "/_bulk?refresh=wait_for")
            .header("Content-Type", "application/x-ndjson")
            .body(ndjson)
            .send()
            .await
            .map_err(|e| format!("backend unreachable: {e}"))?;
        resp.json::<Value>().await.map_err(|e| e.to_string())
    }
}
