//! appsearch-shim: an App Search-compatible API server over plain Elasticsearch / OpenSearch.
mod es;
mod license;
mod model;
mod search;

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use rand::Rng;
use serde_json::{json, Map, Value};
use tokio::sync::RwLock;

use es::Es;
use model::{index_name, Curation, Engine, SynSet};

const META_INDEX: &str = "appsearch-shim-meta";

struct AppState {
    es: Es,
    engines: RwLock<HashMap<String, Engine>>,
    private_keys: Vec<String>,
    search_keys: Vec<String>,
    license: Option<license::License>,
}

type St = Arc<AppState>;

fn reply(status: u16, v: Value) -> Response {
    (StatusCode::from_u16(status).unwrap(), axum::Json(v)).into_response()
}
fn err(status: u16, msg: &str) -> Response {
    reply(status, json!({"errors": [msg]}))
}
fn request_id() -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut r = rand::thread_rng();
    (0..22).map(|_| A[r.gen_range(0..64)] as char).collect()
}
fn new_id(prefix: &str) -> String {
    let mut r = rand::thread_rng();
    let hex: String = (0..24).map(|_| format!("{:x}", r.gen_range(0..16))).collect();
    if prefix.is_empty() { hex } else { format!("{prefix}-{hex}") }
}

fn parse_query(q: &Option<String>) -> Vec<(String, String)> {
    q.as_deref()
        .unwrap_or("")
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            let d = |s: &str| urlencoding::decode(&s.replace('+', " ")).map(|c| c.into_owned()).unwrap_or_default();
            (d(k), d(v))
        })
        .collect()
}

/// Merge query-string params (page[current]=1, ids[]=x, query=...) into a JSON body.
fn params_into_body(params: &[(String, String)], body: &mut Value) {
    if !body.is_object() {
        return;
    }
    for (k, v) in params {
        let val: Value = v.parse::<u64>().map(Value::from).unwrap_or(Value::String(v.clone()));
        if let Some(base) = k.strip_suffix("[]") {
            let arr = body.as_object_mut().unwrap().entry(base.to_string()).or_insert(json!([]));
            if let Some(a) = arr.as_array_mut() {
                a.push(Value::String(v.clone()));
            }
        } else if let Some((outer, inner)) = k.split_once('[') {
            let inner = inner.trim_end_matches(']');
            let o = body.as_object_mut().unwrap().entry(outer.to_string()).or_insert(json!({}));
            if let Some(m) = o.as_object_mut() {
                m.insert(inner.to_string(), val);
            }
        } else if body.get(k).is_none() {
            body[k] = val;
        }
    }
}

impl AppState {
    async fn persist(&self, e: &Engine) -> Result<(), String> {
        let (st, v) = self.es.call("PUT", &format!("/{META_INDEX}/_doc/{}?refresh=wait_for", e.name), Some(&serde_json::to_value(e).unwrap())).await?;
        if st >= 300 {
            return Err(format!("backend error {st}: {v}"));
        }
        Ok(())
    }
    async fn count(&self, e: &Engine) -> u64 {
        let idx = self.indices(e).await;
        if idx.is_empty() {
            return 0;
        }
        match self.es.call("GET", &format!("/{idx}/_count"), None).await {
            Ok((200, v)) => v["count"].as_u64().unwrap_or(0),
            _ => 0,
        }
    }
    async fn indices(&self, e: &Engine) -> String {
        if e.is_meta() {
            e.source_engines.iter().map(|s| index_name(s)).collect::<Vec<_>>().join(",")
        } else {
            index_name(&e.name)
        }
    }
    async fn schema_of(&self, e: &Engine) -> Map<String, Value> {
        if !e.is_meta() {
            return e.schema.clone();
        }
        let engines = self.engines.read().await;
        let mut s = Map::new();
        for src in &e.source_engines {
            if let Some(se) = engines.get(src) {
                for (k, v) in &se.schema {
                    s.entry(k.clone()).or_insert(v.clone());
                }
            }
        }
        s
    }
}

fn page_of(body: &Value, default_size: u64) -> (u64, u64) {
    let p = &body["page"];
    let cur = p["current"].as_u64().unwrap_or(1).max(1);
    let size = p["size"].as_u64().unwrap_or(default_size).max(1);
    (cur, size)
}

fn paged(items: Vec<Value>, cur: u64, size: u64) -> Value {
    let total = items.len() as u64;
    let start = ((cur - 1) * size) as usize;
    let res: Vec<Value> = items.into_iter().skip(start).take(size as usize).collect();
    json!({"meta": {"page": {"current": cur, "total_pages": (total + size - 1) / size, "total_results": total, "size": size}}, "results": res})
}

#[derive(PartialEq)]
enum Role {
    Private,
    Search,
}

fn auth(st: &AppState, headers: &HeaderMap) -> Result<Role, Response> {
    let h = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    if h.is_empty() {
        return Err(reply(401, json!({"error": "You need to sign in before continuing."})));
    }
    let tok = h.strip_prefix("Bearer ").unwrap_or(h).trim();
    if st.private_keys.iter().any(|k| k == tok) {
        return Ok(Role::Private);
    }
    if st.search_keys.iter().any(|k| k == tok) {
        return Ok(Role::Search);
    }
    Err(reply(401, json!({"error": "Invalid credentials"})))
}

async fn handler(State(st): State<St>, method: Method, uri: Uri, RawQuery(q): RawQuery, headers: HeaderMap, body: Bytes) -> Response {
    let mut path = uri.path().trim_end_matches('/').to_string();
    if let Some(p) = path.strip_suffix(".json") {
        path = p.to_string();
    }
    if method == Method::OPTIONS {
        return cors(StatusCode::NO_CONTENT.into_response());
    }
    if path.is_empty() || path == "/" || path == "/api/as/v1/health" || path == "/healthz" {
        let lic = st.license.as_ref().map(|l| json!({"licensee": l.licensee, "plan": l.plan})).unwrap_or(json!("community"));
        return reply(200, json!({"name": "appsearch-shim", "version": env!("CARGO_PKG_VERSION"), "license": lic}));
    }
    let role = match auth(&st, &headers) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let mut b: Value = if body.is_empty() { json!({}) } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return err(400, "Request body must be valid JSON"),
        }
    };
    let params = parse_query(&q);
    params_into_body(&params, &mut b);
    let segs: Vec<String> = path.split('/').filter(|s| !s.is_empty()).map(|s| urlencoding::decode(s).map(|c| c.into_owned()).unwrap_or_default()).collect();
    let s: Vec<&str> = segs.iter().map(|x| x.as_str()).collect();
    if s.len() < 3 || s[0] != "api" || s[1] != "as" {
        return err(404, "Not found");
    }
    let rest = &s[3..];
    let m = method.as_str();
    let search_ok = matches!(rest, ["engines", _, "search"] | ["engines", _, "multi_search"] | ["engines", _, "query_suggestion"] | ["engines", _, "click"]);
    if role == Role::Search && !search_ok {
        return reply(401, json!({"error": "Invalid credentials"}));
    }
    let r = match (m, rest) {
        ("GET", ["engines"]) => list_engines(&st, &b).await,
        ("POST", ["engines"]) => create_engine(&st, &b).await,
        ("GET", ["engines", n]) => with_engine(&st, n, |e| e).await.map(|e| e),
        ("DELETE", ["engines", n]) => delete_engine(&st, n).await,
        ("POST", ["engines", n, "source_engines"]) => meta_sources(&st, n, &b, true).await,
        ("DELETE", ["engines", n, "source_engines"]) => meta_sources(&st, n, &b, false).await,
        ("POST", ["engines", n, "documents"]) | ("PATCH", ["engines", n, "documents"]) => index_documents(&st, n, &b, m == "PATCH").await,
        ("GET", ["engines", n, "documents"]) => get_documents(&st, n, &b).await,
        ("DELETE", ["engines", n, "documents"]) => delete_documents(&st, n, &b).await,
        ("GET", ["engines", n, "documents", "list"]) | ("POST", ["engines", n, "documents", "list"]) => list_documents(&st, n, &b).await,
        ("GET", ["engines", n, "schema"]) => get_schema(&st, n).await,
        ("POST", ["engines", n, "schema"]) => put_schema(&st, n, &b).await,
        ("GET" | "POST", ["engines", n, "search"]) => do_search(&st, n, &b).await.map(|v| v),
        ("POST" | "GET", ["engines", n, "multi_search"]) => multi_search(&st, n, &b).await,
        ("POST" | "GET", ["engines", n, "query_suggestion"]) => query_suggestion(&st, n, &b).await,
        ("POST", ["engines", n, "click"]) => with_engine(&st, n, |_| json!({})).await,
        ("GET", ["engines", n, "synonyms"]) => syn_list(&st, n, &b).await,
        ("POST", ["engines", n, "synonyms"]) => syn_create(&st, n, &b).await,
        ("GET", ["engines", n, "synonyms", id]) => syn_get(&st, n, id).await,
        ("PUT", ["engines", n, "synonyms", id]) => syn_put(&st, n, id, &b).await,
        ("DELETE", ["engines", n, "synonyms", id]) => syn_delete(&st, n, id).await,
        ("GET", ["engines", n, "curations"]) => cur_list(&st, n, &b).await,
        ("POST", ["engines", n, "curations"]) => cur_create(&st, n, &b).await,
        ("GET", ["engines", n, "curations", id]) => cur_get(&st, n, id).await,
        ("PUT", ["engines", n, "curations", id]) => cur_put(&st, n, id, &b).await,
        ("DELETE", ["engines", n, "curations", id]) => cur_delete(&st, n, id).await,
        ("GET", ["engines", n, "search_settings"]) => settings_get(&st, n).await,
        ("PUT", ["engines", n, "search_settings"]) => settings_put(&st, n, Some(&b)).await,
        ("POST", ["engines", n, "search_settings", "reset"]) => settings_put(&st, n, None).await,
        ("POST", ["engines", n, "analytics", "counts"]) => with_engine(&st, n, |_| json!({"results": []})).await,
        ("POST", ["engines", n, "analytics", "queries"]) | ("POST", ["engines", n, "analytics", "clicks"]) => {
            with_engine(&st, n, |_| json!({"meta": {"page": {"current": 1, "total_pages": 0, "total_results": 0, "size": 10}}, "results": []})).await
        }
        _ => Err(err(404, "Not found")),
    };
    match r {
        Ok(v) => reply(200, v),
        Err(resp) => resp,
    }
}

fn cors(mut r: Response) -> Response {
    let h = r.headers_mut();
    h.insert("access-control-allow-origin", "*".parse().unwrap());
    h.insert("access-control-allow-methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS".parse().unwrap());
    h.insert("access-control-allow-headers", "authorization, content-type, x-swiftype-client, x-swiftype-client-version, x-elastic-client-meta".parse().unwrap());
    h.insert("access-control-max-age", "86400".parse().unwrap());
    r
}

async fn with_cors(st: State<St>, method: Method, uri: Uri, q: RawQuery, headers: HeaderMap, body: Bytes) -> Response {
    cors(handler(st, method, uri, q, headers, body).await)
}

type R = Result<Value, Response>;

async fn engine(st: &AppState, n: &str) -> Result<Engine, Response> {
    st.engines.read().await.get(n).cloned().ok_or_else(|| err(404, "Could not find engine."))
}

async fn with_engine<F: FnOnce(Value) -> Value>(st: &AppState, n: &str, f: F) -> R {
    let e = engine(st, n).await?;
    let c = st.count(&e).await;
    Ok(f(e.repr(c)))
}

fn backend(e: String) -> Response {
    err(502, &e)
}

async fn list_engines(st: &AppState, b: &Value) -> R {
    let (cur, size) = page_of(b, 25);
    let mut es: Vec<Engine> = st.engines.read().await.values().cloned().collect();
    es.sort_by(|a, b| b.created.cmp(&a.created));
    let mut items = vec![];
    for e in es {
        let c = st.count(&e).await;
        items.push(e.repr(c));
    }
    Ok(paged(items, cur, size))
}

async fn create_engine(st: &AppState, b: &Value) -> R {
    let name = b["name"].as_str().unwrap_or("").to_string();
    if !model::valid_engine_name(&name) {
        return Err(err(400, "Name must contain only lowercase alphanumeric characters and hyphens"));
    }
    if st.engines.read().await.contains_key(&name) {
        return Err(err(400, "Name is already taken"));
    }
    if st.license.is_none() && st.engines.read().await.len() >= license::COMMUNITY_ENGINES {
        return Err(err(402, "Community mode allows 2 engines. Set APPSEARCH_SHIM_LICENSE to lift the limit: https://appsearch.tensorust.com"));
    }
    let kind = b["type"].as_str().unwrap_or("default");
    let mut e = Engine::new(&name, b["language"].as_str().map(String::from), kind);
    if e.is_meta() {
        let srcs: Vec<String> = b["source_engines"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let engines = st.engines.read().await;
        for sname in &srcs {
            match engines.get(sname) {
                Some(se) if !se.is_meta() => {}
                _ => return Err(err(400, &format!("{sname} is not a valid source engine"))),
            }
        }
        e.source_engines = srcs;
        e.language = None;
    } else {
        let (stc, v) = st.es.call("PUT", &format!("/{}", index_name(&name)), Some(&model::index_body())).await.map_err(backend)?;
        if stc >= 300 && !v.to_string().contains("resource_already_exists") {
            return Err(err(502, &format!("backend error {stc}: {v}")));
        }
    }
    st.persist(&e).await.map_err(backend)?;
    st.engines.write().await.insert(name, e.clone());
    Ok(e.repr(0))
}

async fn delete_engine(st: &AppState, n: &str) -> R {
    let e = engine(st, n).await?;
    if !e.is_meta() {
        st.es.call("DELETE", &format!("/{}", index_name(n)), None).await.map_err(backend)?;
    }
    st.es.call("DELETE", &format!("/{META_INDEX}/_doc/{n}?refresh=wait_for"), None).await.map_err(backend)?;
    let mut w = st.engines.write().await;
    w.remove(n);
    for other in w.values_mut() {
        other.source_engines.retain(|s| s != n);
    }
    Ok(json!({"deleted": true}))
}

async fn meta_sources(st: &AppState, n: &str, b: &Value, add: bool) -> R {
    let mut e = engine(st, n).await?;
    if !e.is_meta() {
        return Err(err(400, "Source engines can only be managed on meta engines"));
    }
    let list: Vec<String> = b.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    {
        let engines = st.engines.read().await;
        for s in &list {
            if add && !engines.get(s).map(|x| !x.is_meta()).unwrap_or(false) {
                return Err(err(400, &format!("{s} is not a valid source engine")));
            }
        }
    }
    if add {
        for s in list {
            if !e.source_engines.contains(&s) {
                e.source_engines.push(s);
            }
        }
    } else {
        e.source_engines.retain(|s| !list.contains(s));
    }
    st.persist(&e).await.map_err(backend)?;
    st.engines.write().await.insert(n.to_string(), e.clone());
    let c = st.count(&e).await;
    Ok(e.repr(c))
}

fn normalize_doc(d: &Value) -> Result<(String, Map<String, Value>, Vec<String>), (Option<String>, String)> {
    let Value::Object(o) = d else { return Err((None, "Document must be a JSON object".into())) };
    let id = match o.get("id") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        None | Some(Value::Null) => new_id(""),
        Some(_) => return Err((None, "Invalid field value: id must be a string or number".into())),
    };
    let mut out = Map::new();
    let mut fields = vec![];
    for (k, v) in o {
        if k == "id" {
            continue;
        }
        if let Err(e) = model::valid_field_name(k) {
            return Err((Some(id), e));
        }
        let v = match v {
            Value::Object(_) => return Err((Some(id), format!("Invalid field value: Value '{v}' cannot be a hash for field '{k}'"))),
            Value::Bool(b) => Value::String(b.to_string()),
            Value::Array(a) if a.iter().any(|x| x.is_object() || x.is_array()) => {
                return Err((Some(id), format!("Invalid field value: Value '{v}' cannot be a nested array or hash for field '{k}'")))
            }
            other => other.clone(),
        };
        out.insert(k.clone(), v);
        fields.push(k.clone());
    }
    out.insert("id".into(), Value::String(id.clone()));
    Ok((id, out, fields))
}

async fn index_documents(st: &AppState, n: &str, b: &Value, patch: bool) -> R {
    let mut e = engine(st, n).await?;
    if e.is_meta() {
        return Err(err(400, "Documents cannot be indexed into meta engines"));
    }
    let docs: Vec<Value> = match b {
        Value::Array(a) => a.clone(),
        Value::Object(_) => vec![b.clone()],
        _ => return Err(err(400, "Request body must be an array of documents")),
    };
    if docs.len() > 100 {
        return Err(err(413, "Too many documents in a single request (max 100)"));
    }
    if st.license.is_none() && !patch && st.count(&e).await + docs.len() as u64 > license::COMMUNITY_DOCS {
        return Err(err(402, "Community mode allows 10,000 documents per engine. Set APPSEARCH_SHIM_LICENSE to lift the limit: https://appsearch.tensorust.com"));
    }
    let idx = index_name(n);
    let mut results: Vec<Value> = vec![];
    let mut nd = String::new();
    let mut slots = vec![];
    let mut new_fields = false;
    for d in &docs {
        if patch && d.get("id").map(|v| v.is_null()).unwrap_or(true) {
            results.push(json!({"id": null, "errors": ["Missing required key 'id'"]}));
            continue;
        }
        match normalize_doc(d) {
            Ok((id, doc, fields)) => {
                for f in fields {
                    if !e.schema.contains_key(&f) {
                        e.schema.insert(f, json!("text"));
                        new_fields = true;
                    }
                }
                if patch {
                    nd.push_str(&json!({"update": {"_index": idx, "_id": id}}).to_string());
                    nd.push('\n');
                    nd.push_str(&json!({"doc": doc}).to_string());
                } else {
                    nd.push_str(&json!({"index": {"_index": idx, "_id": id}}).to_string());
                    nd.push('\n');
                    nd.push_str(&Value::Object(doc).to_string());
                }
                nd.push('\n');
                slots.push(results.len());
                results.push(json!({"id": id, "errors": []}));
            }
            Err((id, msg)) => results.push(json!({"id": id, "errors": [msg]})),
        }
    }
    if new_fields {
        st.persist(&e).await.map_err(backend)?;
        st.engines.write().await.insert(n.to_string(), e.clone());
    }
    if !nd.is_empty() {
        let resp = st.es.bulk(nd).await.map_err(backend)?;
        if let Some(items) = resp["items"].as_array() {
            for (i, it) in items.iter().enumerate() {
                let op = it.as_object().and_then(|o| o.values().next()).cloned().unwrap_or(Value::Null);
                if op.get("error").is_some() {
                    let msg = if op["status"] == 404 { "Could not find document".to_string() } else { op["error"]["reason"].as_str().unwrap_or("indexing failed").to_string() };
                    results[slots[i]]["errors"] = json!([msg]);
                }
            }
        }
    }
    Ok(Value::Array(results))
}

fn ids_of(b: &Value) -> Vec<String> {
    let src = if b.is_array() { b.clone() } else { b["ids"].clone() };
    src.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from).or_else(|| x.as_i64().map(|n| n.to_string()))).collect()).unwrap_or_default()
}

async fn get_documents(st: &AppState, n: &str, b: &Value) -> R {
    let e = engine(st, n).await?;
    let ids = ids_of(b);
    let (_, v) = st.es.call("POST", &format!("/{}/_mget", index_name(&e.name)), Some(&json!({"ids": ids}))).await.map_err(backend)?;
    let docs = v["docs"].as_array().cloned().unwrap_or_default();
    Ok(Value::Array(docs.iter().map(|d| if d["found"] == true { d["_source"].clone() } else { Value::Null }).collect()))
}

async fn delete_documents(st: &AppState, n: &str, b: &Value) -> R {
    let e = engine(st, n).await?;
    let ids = ids_of(b);
    if ids.is_empty() {
        return Ok(json!([]));
    }
    let idx = index_name(&e.name);
    let nd: String = ids.iter().map(|id| format!("{}\n", json!({"delete": {"_index": idx, "_id": id}}))).collect();
    let resp = st.es.bulk(nd).await.map_err(backend)?;
    let items = resp["items"].as_array().cloned().unwrap_or_default();
    Ok(Value::Array(ids.iter().zip(items.iter()).map(|(id, it)| json!({"id": id, "deleted": it["delete"]["result"] == "deleted"})).collect()))
}

async fn list_documents(st: &AppState, n: &str, b: &Value) -> R {
    let e = engine(st, n).await?;
    let (cur, size) = page_of(b, 100);
    if size > 100 || cur * size > 10_000 {
        return Err(err(400, "Page size must be between 1 and 100 and current * size <= 10000"));
    }
    let idx = st.indices(&e).await;
    let q = json!({"query": {"match_all": {}}, "sort": [{"id": "asc"}], "from": (cur - 1) * size, "size": size, "track_total_hits": true});
    let (_, v) = st.es.call("POST", &format!("/{idx}/_search"), Some(&q)).await.map_err(backend)?;
    let total = v["hits"]["total"]["value"].as_u64().unwrap_or(0);
    let res: Vec<Value> = v["hits"]["hits"].as_array().cloned().unwrap_or_default().iter().map(|h| h["_source"].clone()).collect();
    Ok(json!({"meta": {"page": {"current": cur, "total_pages": (total + size - 1) / size, "total_results": total, "size": size}}, "results": res}))
}

async fn get_schema(st: &AppState, n: &str) -> R {
    let e = engine(st, n).await?;
    Ok(Value::Object(st.schema_of(&e).await))
}

async fn put_schema(st: &AppState, n: &str, b: &Value) -> R {
    let mut e = engine(st, n).await?;
    if e.is_meta() {
        return Err(err(400, "Schema cannot be changed on meta engines"));
    }
    let Value::Object(m) = b else { return Err(err(400, "Schema must be an object")) };
    for (k, t) in m {
        model::valid_field_name(k).map_err(|x| err(400, &x))?;
        let ts = t.as_str().unwrap_or("");
        if !["text", "number", "date", "geolocation"].contains(&ts) {
            return Err(err(400, &format!("Invalid field type: {ts} for {k}")));
        }
        e.schema.insert(k.clone(), json!(ts));
    }
    st.persist(&e).await.map_err(backend)?;
    st.engines.write().await.insert(n.to_string(), e.clone());
    Ok(Value::Object(e.schema))
}

async fn do_search(st: &AppState, n: &str, b: &Value) -> R {
    let e = engine(st, n).await?;
    let schema = st.schema_of(&e).await;
    let built = search::build(&schema, &e, b).map_err(|m| err(400, &m))?;
    let idx = st.indices(&e).await;
    if idx.is_empty() {
        return Ok(json!({"meta": {"alerts": [], "warnings": [], "precision": 2, "page": {"current": built.current, "total_pages": 0, "total_results": 0, "size": built.size}, "engine": {"name": e.name, "type": e.kind}, "request_id": request_id()}, "results": []}));
    }
    let (stc, v) = st.es.call("POST", &format!("/{idx}/_search"), Some(&built.body)).await.map_err(backend)?;
    if stc >= 300 {
        return Err(err(400, &format!("Search failed: {}", v["error"]["root_cause"][0]["reason"].as_str().unwrap_or("backend error"))));
    }
    let total = v["hits"]["total"]["value"].as_u64().unwrap_or(0);
    let results: Vec<Value> = v["hits"]["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|h| {
            if e.is_meta() {
                let src = h["_index"].as_str().unwrap_or("").trim_start_matches("appsearch-shim-e-").to_string();
                search::result(h, &src, Some(&src), &built.result_fields)
            } else {
                search::result(h, &e.name, None, &built.result_fields)
            }
        })
        .collect();
    let size = built.size.max(1);
    let precision = e.search_settings.as_ref().and_then(|s| s["precision"].as_u64()).unwrap_or(2);
    let mut out = json!({
        "meta": {"alerts": [], "warnings": [], "precision": precision, "page": {"current": built.current, "total_pages": (total.min(10_000) + size - 1) / size, "total_results": total, "size": built.size}, "engine": {"name": e.name, "type": e.kind}, "request_id": request_id()},
        "results": results
    });
    if !built.facets.is_empty() {
        out["facets"] = search::facets(&v["aggregations"], &built.facets);
    }
    Ok(out)
}

async fn multi_search(st: &AppState, n: &str, b: &Value) -> R {
    let qs = b["queries"].as_array().cloned().unwrap_or_default();
    if qs.len() > 10 {
        return Err(err(400, "Multi-search is limited to 10 queries"));
    }
    let mut out = vec![];
    for q in qs {
        match do_search(st, n, &q).await {
            Ok(v) => out.push(v),
            Err(r) => return Err(r),
        }
    }
    Ok(Value::Array(out))
}

async fn query_suggestion(st: &AppState, n: &str, b: &Value) -> R {
    let e = engine(st, n).await?;
    let schema = st.schema_of(&e).await;
    let q = b["query"].as_str().unwrap_or("").to_string();
    let size = b["size"].as_u64().unwrap_or(10).clamp(1, 20) as usize;
    let fields: Vec<String> = b
        .pointer("/types/documents/fields")
        .and_then(|f| f.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_else(|| schema.iter().filter(|(_, t)| t.as_str() == Some("text")).map(|(k, _)| k.clone()).collect());
    let idx = st.indices(&e).await;
    let body = json!({"size": 100, "_source": fields, "query": {"multi_match": {"query": q, "fields": fields, "type": "bool_prefix"}}});
    let (_, v) = st.es.call("POST", &format!("/{idx}/_search"), Some(&body)).await.map_err(backend)?;
    let mut texts = vec![];
    for h in v["hits"]["hits"].as_array().cloned().unwrap_or_default() {
        for f in &fields {
            match &h["_source"][f] {
                Value::String(s) => texts.push(s.clone()),
                Value::Array(a) => texts.extend(a.iter().filter_map(|x| x.as_str().map(String::from))),
                _ => {}
            }
        }
    }
    let sug: Vec<Value> = search::suggestions(&q, &texts, size).into_iter().map(|s| json!({"suggestion": s})).collect();
    Ok(json!({"results": {"documents": sug}, "meta": {"request_id": request_id()}}))
}

async fn save(st: &AppState, e: &Engine) -> Result<(), Response> {
    st.persist(e).await.map_err(backend)?;
    st.engines.write().await.insert(e.name.clone(), e.clone());
    Ok(())
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

async fn syn_list(st: &AppState, n: &str, b: &Value) -> R {
    let e = engine(st, n).await?;
    let (cur, size) = page_of(b, 25);
    Ok(paged(e.synonyms.iter().map(|s| serde_json::to_value(s).unwrap()).collect(), cur, size))
}
async fn syn_create(st: &AppState, n: &str, b: &Value) -> R {
    let mut e = engine(st, n).await?;
    let syns = str_list(&b["synonyms"]);
    if syns.len() < 2 {
        return Err(err(400, "Synonym set must contain at least two synonyms"));
    }
    if syns.len() > 32 {
        return Err(err(400, "Synonym set must contain at most 32 synonyms"));
    }
    let s = SynSet { id: new_id("syn"), synonyms: syns };
    e.synonyms.push(s.clone());
    save(st, &e).await?;
    Ok(serde_json::to_value(s).unwrap())
}
async fn syn_get(st: &AppState, n: &str, id: &str) -> R {
    let e = engine(st, n).await?;
    e.synonyms.iter().find(|s| s.id == id).map(|s| serde_json::to_value(s).unwrap()).ok_or_else(|| err(404, "Could not find synonym set."))
}
async fn syn_put(st: &AppState, n: &str, id: &str, b: &Value) -> R {
    let mut e = engine(st, n).await?;
    let syns = str_list(&b["synonyms"]);
    if syns.len() < 2 {
        return Err(err(400, "Synonym set must contain at least two synonyms"));
    }
    let s = e.synonyms.iter_mut().find(|s| s.id == id).ok_or_else(|| err(404, "Could not find synonym set."))?;
    s.synonyms = syns;
    let out = serde_json::to_value(&*s).unwrap();
    save(st, &e).await?;
    Ok(out)
}
async fn syn_delete(st: &AppState, n: &str, id: &str) -> R {
    let mut e = engine(st, n).await?;
    let before = e.synonyms.len();
    e.synonyms.retain(|s| s.id != id);
    if e.synonyms.len() == before {
        return Err(err(404, "Could not find synonym set."));
    }
    save(st, &e).await?;
    Ok(json!({"deleted": true}))
}

async fn cur_list(st: &AppState, n: &str, b: &Value) -> R {
    let e = engine(st, n).await?;
    let (cur, size) = page_of(b, 25);
    Ok(paged(e.curations.iter().map(|c| serde_json::to_value(c).unwrap()).collect(), cur, size))
}
fn cur_from(b: &Value, id: String) -> Result<Curation, Response> {
    let queries = str_list(&b["queries"]);
    if queries.is_empty() {
        return Err(err(400, "Queries must contain at least one query"));
    }
    Ok(Curation { id, queries, promoted: str_list(&b["promoted"]), hidden: str_list(&b["hidden"]) })
}
async fn cur_create(st: &AppState, n: &str, b: &Value) -> R {
    let mut e = engine(st, n).await?;
    let c = cur_from(b, new_id("cur"))?;
    for q in &c.queries {
        if e.curations.iter().any(|x| x.queries.iter().any(|y| y.eq_ignore_ascii_case(q))) {
            return Err(err(400, &format!("A curation for query '{q}' already exists")));
        }
    }
    let id = c.id.clone();
    e.curations.push(c);
    save(st, &e).await?;
    Ok(json!({"id": id}))
}
async fn cur_get(st: &AppState, n: &str, id: &str) -> R {
    let e = engine(st, n).await?;
    e.curations.iter().find(|c| c.id == id).map(|c| serde_json::to_value(c).unwrap()).ok_or_else(|| err(404, "Could not find curation."))
}
async fn cur_put(st: &AppState, n: &str, id: &str, b: &Value) -> R {
    let mut e = engine(st, n).await?;
    let c = cur_from(b, id.to_string())?;
    let slot = e.curations.iter_mut().find(|c| c.id == id).ok_or_else(|| err(404, "Could not find curation."))?;
    *slot = c;
    save(st, &e).await?;
    Ok(json!({"id": id}))
}
async fn cur_delete(st: &AppState, n: &str, id: &str) -> R {
    let mut e = engine(st, n).await?;
    let before = e.curations.len();
    e.curations.retain(|c| c.id != id);
    if e.curations.len() == before {
        return Err(err(404, "Could not find curation."));
    }
    save(st, &e).await?;
    Ok(json!({"deleted": true}))
}

fn default_settings(e: &Engine, schema: &Map<String, Value>) -> Value {
    let sf: Map<String, Value> = schema.iter().filter(|(_, t)| t.as_str() == Some("text")).map(|(k, _)| (k.clone(), json!({"weight": 1}))).collect();
    let rf: Map<String, Value> = schema.keys().map(|k| (k.clone(), json!({"raw": {}}))).collect();
    let _ = e;
    json!({"search_fields": sf, "result_fields": rf, "boosts": {}, "precision": 2, "precision_enabled": true})
}
async fn settings_get(st: &AppState, n: &str) -> R {
    let e = engine(st, n).await?;
    let schema = st.schema_of(&e).await;
    let mut d = default_settings(&e, &schema);
    if let Some(Value::Object(s)) = &e.search_settings {
        for (k, v) in s {
            d[k] = v.clone();
        }
    }
    Ok(d)
}
async fn settings_put(st: &AppState, n: &str, b: Option<&Value>) -> R {
    let mut e = engine(st, n).await?;
    if let Some(b) = b {
        if let Some(p) = b["precision"].as_u64() {
            if !(1..=11).contains(&p) {
                return Err(err(400, "Precision must be between 1 and 11"));
            }
        }
        if let Some(Value::Object(sf)) = b.get("search_fields") {
            let schema = st.schema_of(&e).await;
            for f in sf.keys() {
                if schema.get(f).and_then(|t| t.as_str()) != Some("text") {
                    return Err(err(400, &format!("Search field '{f}' must be a text field in the schema")));
                }
            }
        }
    }
    e.search_settings = b.cloned();
    save(st, &e).await?;
    settings_get(st, n).await
}

async fn load_engines(es: &Es) -> HashMap<String, Engine> {
    let mut out = HashMap::new();
    let (stc, _) = es.call("HEAD", &format!("/{META_INDEX}"), None).await.unwrap_or((0, Value::Null));
    if stc == 404 {
        let _ = es.call("PUT", &format!("/{META_INDEX}"), Some(&json!({"settings": {"number_of_shards": 1, "number_of_replicas": 0}, "mappings": {"dynamic": false}}))).await;
        return out;
    }
    if let Ok((_, v)) = es.call("POST", &format!("/{META_INDEX}/_search"), Some(&json!({"size": 10000, "query": {"match_all": {}}}))).await {
        for h in v["hits"]["hits"].as_array().cloned().unwrap_or_default() {
            if let Ok(e) = serde_json::from_value::<Engine>(h["_source"].clone()) {
                out.insert(e.name.clone(), e);
            }
        }
    }
    out
}

fn env_list(k: &str) -> Vec<String> {
    std::env::var(k).unwrap_or_default().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

#[tokio::main]
async fn main() {
    let es_url = std::env::var("ELASTICSEARCH_URL").unwrap_or_else(|_| "http://localhost:9200".into());
    let es_auth = std::env::var("ELASTICSEARCH_API_KEY").ok().map(|k| format!("ApiKey {k}")).or_else(|| {
        let u = std::env::var("ELASTICSEARCH_USERNAME").ok()?;
        let p = std::env::var("ELASTICSEARCH_PASSWORD").unwrap_or_default();
        use base64::Engine as _;
        Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))))
    });
    let es = Es::new(&es_url, es_auth);
    let private_keys = env_list("APPSEARCH_PRIVATE_KEYS");
    let search_keys = env_list("APPSEARCH_SEARCH_KEYS");
    if private_keys.is_empty() {
        eprintln!("APPSEARCH_PRIVATE_KEYS is required (comma-separated private-... keys)");
        std::process::exit(2);
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let license = match std::env::var("APPSEARCH_SHIM_LICENSE") {
        Ok(k) if !k.trim().is_empty() => match license::verify(&k, now) {
            Ok(l) => {
                eprintln!("license: {} ({})", l.licensee, l.plan);
                Some(l)
            }
            Err(e) => {
                eprintln!("license rejected: {e}; running in Community mode");
                None
            }
        },
        _ => None,
    };
    let engines = load_engines(&es).await;
    eprintln!("appsearch-shim {} backend={es_url} engines={}", env!("CARGO_PKG_VERSION"), engines.len());
    let st = Arc::new(AppState { es, engines: RwLock::new(engines), private_keys, search_keys, license });
    let app = Router::new().fallback(with_cors).with_state(st);
    let bind = std::env::var("BIND").unwrap_or_else(|_| "0.0.0.0:3002".into());
    let listener = tokio::net::TcpListener::bind(&bind).await.expect("bind");
    axum::serve(listener, app).await.unwrap();
}
