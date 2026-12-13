//! Translate App Search search requests into Elasticsearch query DSL and back.
use serde_json::{json, Map, Value};

use crate::model::Engine;

pub type Schema = Map<String, Value>;

fn ftype<'a>(schema: &'a Schema, field: &str) -> &'a str {
    schema.get(field).and_then(|v| v.as_str()).unwrap_or("text")
}

/// ES path used for exact matching / sorting / aggregating on an App Search field.
pub fn exact_path(schema: &Schema, field: &str) -> String {
    if field == "id" {
        return "id".into();
    }
    match ftype(schema, field) {
        "number" => format!("{field}.num"),
        "date" => format!("{field}.date"),
        "geolocation" => format!("{field}.geo"),
        _ => format!("{field}.kw"),
    }
}

fn scalar_to_term(schema: &Schema, field: &str, v: &Value) -> Value {
    let path = exact_path(schema, field);
    let val = match (ftype(schema, field), v) {
        ("text", Value::Number(n)) => Value::String(n.to_string()),
        ("text", Value::Bool(b)) => Value::String(b.to_string()),
        _ => v.clone(),
    };
    json!({"term": {path: val}})
}

fn range_clause(schema: &Schema, field: &str, r: &Map<String, Value>) -> Result<Value, String> {
    if ftype(schema, field) == "geolocation" {
        let center = r.get("center").ok_or("geolocation filters need a center")?;
        let unit = r.get("unit").and_then(|u| u.as_str()).unwrap_or("km");
        let center = geo_point(center);
        if let Some(d) = r.get("distance") {
            return Ok(json!({"geo_distance": {"distance": format!("{}{}", num(d), unit), exact_path(schema, field): center}}));
        }
        let mut b = vec![];
        if let Some(t) = r.get("to") {
            b.push(json!({"geo_distance": {"distance": format!("{}{}", num(t), unit), exact_path(schema, field): center}}));
        }
        let mut q = json!({"bool": {"filter": b}});
        if let Some(f) = r.get("from") {
            q["bool"]["must_not"] = json!([{"geo_distance": {"distance": format!("{}{}", num(f), unit), exact_path(schema, field): center}}]);
        }
        return Ok(q);
    }
    let mut rr = Map::new();
    if let Some(f) = r.get("from") {
        rr.insert("gte".into(), f.clone());
    }
    if let Some(t) = r.get("to") {
        rr.insert("lt".into(), t.clone());
    }
    Ok(json!({"range": {exact_path(schema, field): rr}}))
}

fn num(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => "0".into(),
    }
}

fn geo_point(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(s.clone()),
        Value::Array(a) if a.len() == 2 => json!({"lat": a[0], "lon": a[1]}),
        other => other.clone(),
    }
}

fn field_condition(schema: &Schema, field: &str, cond: &Value) -> Result<Value, String> {
    if field != "id" && !schema.contains_key(field) {
        return Err(format!("Filters contains invalid key '{field}'"));
    }
    match cond {
        Value::Array(items) => {
            let mut should = vec![];
            for it in items {
                should.push(field_condition(schema, field, it)?);
            }
            Ok(json!({"bool": {"should": should, "minimum_should_match": 1}}))
        }
        Value::Object(r) => range_clause(schema, field, r),
        v => Ok(scalar_to_term(schema, field, v)),
    }
}

/// App Search filter object -> ES bool query.
pub fn filter(schema: &Schema, f: &Value) -> Result<Value, String> {
    let obj = match f {
        Value::Object(o) => o,
        Value::Array(a) => {
            let mut must = vec![];
            for x in a {
                must.push(filter(schema, x)?);
            }
            return Ok(json!({"bool": {"filter": must}}));
        }
        _ => return Err("Filters must be an object".into()),
    };
    let mut must = vec![];
    let mut should = vec![];
    let mut must_not = vec![];
    for (k, v) in obj {
        let list = |v: &Value| -> Result<Vec<Value>, String> {
            match v {
                Value::Array(a) => a.iter().map(|x| filter(schema, x)).collect(),
                o => Ok(vec![filter(schema, o)?]),
            }
        };
        match k.as_str() {
            "all" => must.extend(list(v)?),
            "any" => should.extend(list(v)?),
            "none" => must_not.extend(list(v)?),
            field => must.push(field_condition(schema, field, v)?),
        }
    }
    let mut b = json!({"filter": must, "must_not": must_not});
    if !should.is_empty() {
        b["should"] = Value::Array(should);
        b["minimum_should_match"] = json!(1);
    }
    Ok(json!({"bool": b}))
}

/// Search fields (with weights) to query.
pub fn search_fields(schema: &Schema, eng: &Engine, req: &Value) -> Vec<String> {
    let sf = req.get("search_fields").or_else(|| eng.search_settings.as_ref().and_then(|s| s.get("search_fields")));
    if let Some(Value::Object(m)) = sf {
        if !m.is_empty() {
            return m
                .iter()
                .map(|(f, o)| {
                    let w = o.get("weight").and_then(|w| w.as_f64()).unwrap_or(1.0);
                    format!("{f}^{w}")
                })
                .collect();
        }
    }
    let mut v: Vec<String> = schema.iter().filter(|(_, t)| t.as_str() == Some("text")).map(|(f, _)| f.clone()).collect();
    if v.is_empty() {
        v.push("*".into());
    }
    v
}

/// Expand the query string with the engine's synonym sets.
pub fn query_variants(eng: &Engine, q: &str) -> Vec<String> {
    let mut out = vec![q.to_string()];
    let lq = q.to_lowercase();
    for set in &eng.synonyms {
        let hit = set.synonyms.iter().find(|s| contains_phrase(&lq, &s.to_lowercase()));
        if let Some(h) = hit {
            for s in &set.synonyms {
                if s != h {
                    out.push(lq.replace(&h.to_lowercase(), &s.to_lowercase()));
                }
            }
        }
    }
    out.dedup();
    out
}

fn contains_phrase(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let h = format!(" {} ", tokens(hay).join(" "));
    let n = format!(" {} ", tokens(needle).join(" "));
    h.contains(&n)
}

pub fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect()
}

fn boosts(schema: &Schema, b: &Value) -> Vec<Value> {
    let mut fns = vec![];
    let Value::Object(m) = b else { return fns };
    for (field, spec) in m {
        let specs: Vec<&Value> = match spec {
            Value::Array(a) => a.iter().collect(),
            o => vec![o],
        };
        for s in specs {
            let factor = s.get("factor").and_then(|f| f.as_f64()).unwrap_or(1.0);
            match s.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "value" => {
                    let vals: Vec<Value> = match s.get("value") {
                        Some(Value::Array(a)) => a.clone(),
                        Some(v) => vec![v.clone()],
                        None => vec![],
                    };
                    for v in vals {
                        fns.push(json!({"filter": scalar_to_term(schema, field, &v), "weight": factor}));
                    }
                }
                "functional" => {
                    let modifier = match s.get("function").and_then(|f| f.as_str()).unwrap_or("linear") {
                        "logarithmic" => "log1p",
                        "exponential" => "square",
                        _ => "none",
                    };
                    fns.push(json!({"field_value_factor": {"field": exact_path(schema, field), "factor": factor, "modifier": modifier, "missing": 0}}));
                }
                "proximity" => {
                    let func = match s.get("function").and_then(|f| f.as_str()).unwrap_or("gaussian") {
                        "exponential" => "exp",
                        "linear" => "linear",
                        _ => "gauss",
                    };
                    let center = s.get("center").cloned().unwrap_or(Value::Null);
                    let scale = match ftype(schema, field) {
                        "date" => json!("30d"),
                        "geolocation" => json!("10km"),
                        _ => json!(center.as_f64().map(|c| (c.abs() * 0.1).max(1.0)).unwrap_or(1.0)),
                    };
                    let origin = if ftype(schema, field) == "geolocation" { geo_point(&center) } else { center };
                    fns.push(json!({func: {exact_path(schema, field): {"origin": origin, "scale": scale}}, "weight": factor}));
                }
                _ => {}
            }
        }
    }
    fns
}

pub struct Built {
    pub body: Value,
    pub current: u64,
    pub size: u64,
    pub result_fields: Option<Map<String, Value>>,
    pub facets: Vec<(String, Vec<Value>)>,
}

/// Build the ES search body for an App Search request against an engine.
pub fn build(schema: &Schema, eng: &Engine, req: &Value) -> Result<Built, String> {
    let q = req.get("query").and_then(|q| q.as_str()).unwrap_or("").trim().to_string();
    let page = req.get("page").cloned().unwrap_or(json!({}));
    let current = page.get("current").and_then(|v| v.as_u64()).unwrap_or(1).max(1);
    let size = page.get("size").and_then(|v| v.as_u64()).unwrap_or(10);
    if size > 1000 {
        return Err("Page size must be less than or equal to 1000".into());
    }
    if current * size > 10_000 && size > 0 {
        return Err("Page current and size must not exceed 10000 results".into());
    }
    let fields = search_fields(schema, eng, req);
    let main = if q.is_empty() {
        json!({"match_all": {}})
    } else {
        let mut should = vec![];
        for (i, v) in query_variants(eng, &q).iter().enumerate() {
            let w = if i == 0 { 1.0 } else { 0.9 };
            let sub = |suffix: &str, scale: f64| -> Vec<String> {
                fields.iter().map(|f| {
                    let (name, wt) = f.split_once('^').map(|(a, b)| (a.to_string(), b.parse::<f64>().unwrap_or(1.0))).unwrap_or((f.clone(), 1.0));
                    if name == "*" { format!("*{suffix}") } else { format!("{name}{suffix}^{}", wt * scale) }
                }).collect()
            };
            should.push(json!({"multi_match": {"lenient": true, "query": v, "fields": fields, "type": "best_fields", "operator": "or", "boost": w}}));
            should.push(json!({"multi_match": {"lenient": true, "query": v, "fields": fields, "type": "phrase", "boost": 2.0 * w}}));
            should.push(json!({"multi_match": {"lenient": true, "query": v, "fields": sub(".stem", 0.95), "type": "best_fields", "boost": w}}));
            should.push(json!({"multi_match": {"lenient": true, "query": v, "fields": sub(".prefix", 0.1), "type": "best_fields", "boost": w}}));
            should.push(json!({"multi_match": {"lenient": true, "query": v, "fields": fields, "type": "best_fields", "fuzziness": "AUTO", "prefix_length": 1, "boost": 0.3 * w}}));
        }
        json!({"bool": {"should": should, "minimum_should_match": 1}})
    };
    let mut filters = vec![];
    if let Some(f) = req.get("filters") {
        filters.push(filter(schema, f)?);
    }
    // curations
    let mut must_not = vec![];
    let mut promoted: Vec<String> = vec![];
    let lq = q.to_lowercase();
    if let Some(c) = eng.curations.iter().find(|c| c.queries.iter().any(|x| x.to_lowercase() == lq)) {
        promoted = c.promoted.clone();
        if !c.hidden.is_empty() {
            must_not.push(json!({"ids": {"values": c.hidden}}));
        }
    }
    let scored = {
        let bs = req.get("boosts").or_else(|| eng.search_settings.as_ref().and_then(|s| s.get("boosts")));
        let fns = bs.map(|b| boosts(schema, b)).unwrap_or_default();
        if fns.is_empty() {
            main
        } else {
            json!({"function_score": {"query": main, "functions": fns, "score_mode": "sum", "boost_mode": "multiply"}})
        }
    };
    let mut should = vec![scored];
    let n = promoted.len();
    for (i, id) in promoted.iter().enumerate() {
        should.push(json!({"constant_score": {"filter": {"ids": {"values": [id]}}, "boost": 1e12 * (n - i) as f64}}));
    }
    let query = json!({"bool": {"should": should, "minimum_should_match": 1, "filter": filters, "must_not": must_not}});

    let mut body = json!({"query": query, "from": (current - 1) * size, "size": size, "track_total_hits": true});
    // sort
    if let Some(s) = req.get("sort") {
        let items: Vec<&Value> = match s {
            Value::Array(a) => a.iter().collect(),
            o => vec![o],
        };
        let mut sort = vec![];
        if !promoted.is_empty() {
            sort.push(json!({"_score": "desc"}));
        }
        for it in items {
            if let Value::Object(m) = it {
                for (f, dir) in m {
                    if f == "_score" {
                        sort.push(json!({"_score": dir}));
                    } else if let Value::Object(g) = dir {
                        let c = g.get("center").map(geo_point).unwrap_or(Value::Null);
                        sort.push(json!({"_geo_distance": {exact_path(schema, f): c, "order": g.get("order").cloned().unwrap_or(json!("asc"))}}));
                    } else {
                        sort.push(json!({exact_path(schema, f): {"order": dir, "unmapped_type": "keyword"}}));
                    }
                }
            }
        }
        body["sort"] = Value::Array(sort);
    }
    // result fields / snippets
    let rf = req
        .get("result_fields")
        .or_else(|| eng.search_settings.as_ref().and_then(|s| s.get("result_fields")).filter(|v| v.as_object().map(|o| !o.is_empty()).unwrap_or(false)))
        .and_then(|v| v.as_object().cloned());
    if let Some(rf) = &rf {
        let mut hl = Map::new();
        for (f, spec) in rf {
            if let Some(sn) = spec.get("snippet") {
                let sz = sn.get("size").and_then(|s| s.as_u64()).unwrap_or(100);
                hl.insert(f.clone(), json!({"fragment_size": sz, "number_of_fragments": 1, "no_match_size": 0}));
            }
        }
        if !hl.is_empty() {
            body["highlight"] = json!({"fields": hl, "pre_tags": ["<em>"], "post_tags": ["</em>"], "require_field_match": false});
        }
    }
    // facets
    let mut facets = vec![];
    if let Some(Value::Object(fm)) = req.get("facets") {
        let mut aggs = Map::new();
        for (field, spec) in fm {
            if !schema.contains_key(field) {
                return Err(format!("Facets contains invalid field: {field}"));
            }
            let specs: Vec<Value> = match spec {
                Value::Array(a) => a.clone(),
                o => vec![o.clone()],
            };
            for (i, s) in specs.iter().enumerate() {
                let key = format!("{field}__{i}");
                let path = exact_path(schema, field);
                let agg = match s.get("type").and_then(|t| t.as_str()).unwrap_or("value") {
                    "range" => {
                        let ranges: Vec<Value> = s
                            .get("ranges")
                            .and_then(|r| r.as_array())
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .map(|r| {
                                let mut o = Map::new();
                                if let Some(f) = r.get("from") {
                                    o.insert("from".into(), f.clone());
                                }
                                if let Some(t) = r.get("to") {
                                    o.insert("to".into(), t.clone());
                                }
                                if let Some(n) = r.get("name") {
                                    o.insert("key".into(), n.clone());
                                }
                                Value::Object(o)
                            })
                            .collect();
                        match ftype(schema, field) {
                            "date" => json!({"date_range": {"field": path, "ranges": ranges}}),
                            "geolocation" => json!({"geo_distance": {"field": path, "origin": geo_point(s.get("center").unwrap_or(&Value::Null)), "unit": s.get("unit").cloned().unwrap_or(json!("km")), "ranges": ranges}}),
                            _ => json!({"range": {"field": path, "ranges": ranges}}),
                        }
                    }
                    _ => {
                        let sz = s.get("size").and_then(|x| x.as_u64()).unwrap_or(10);
                        let order = match s.get("sort") {
                            Some(o) if o.get("value").is_some() => json!({"_key": o["value"]}),
                            Some(o) if o.get("count").is_some() => json!({"_count": o["count"]}),
                            _ => json!({"_count": "desc"}),
                        };
                        json!({"terms": {"field": path, "size": sz, "order": order}})
                    }
                };
                aggs.insert(key, agg);
            }
            facets.push((field.clone(), specs));
        }
        body["aggs"] = Value::Object(aggs);
    }
    Ok(Built { body, current, size, result_fields: rf, facets })
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn truncate(v: &Value, n: usize) -> Value {
    match v {
        Value::String(s) if s.chars().count() > n => Value::String(s.chars().take(n).collect()),
        o => o.clone(),
    }
}

/// Convert one ES hit into an App Search result object.
pub fn result(hit: &Value, engine_name: &str, id_prefix: Option<&str>, rf: &Option<Map<String, Value>>) -> Value {
    let src = hit.get("_source").and_then(|s| s.as_object()).cloned().unwrap_or_default();
    let raw_id = src.get("id").and_then(|v| v.as_str()).unwrap_or_else(|| hit["_id"].as_str().unwrap_or("")).to_string();
    let id = match id_prefix {
        Some(p) => format!("{p}|{raw_id}"),
        None => raw_id,
    };
    let mut out = Map::new();
    match rf {
        None => {
            for (k, v) in &src {
                out.insert(k.clone(), json!({"raw": v}));
            }
        }
        Some(rf) => {
            for (f, spec) in rf {
                let mut o = Map::new();
                let v = if f == "id" { Some(Value::String(id.clone())) } else { src.get(f).cloned() };
                if let Some(r) = spec.get("raw") {
                    if let Some(v) = &v {
                        let n = r.get("size").and_then(|s| s.as_u64()).map(|s| s as usize);
                        o.insert("raw".into(), n.map(|n| truncate(v, n)).unwrap_or(v.clone()));
                    }
                }
                if let Some(sn) = spec.get("snippet") {
                    let hl = hit.pointer(&format!("/highlight/{f}/0")).cloned();
                    let fallback = sn.get("fallback").and_then(|b| b.as_bool()).unwrap_or(false);
                    let sz = sn.get("size").and_then(|s| s.as_u64()).unwrap_or(100) as usize;
                    let snip = match (hl, fallback, &v) {
                        (Some(h), _, _) => h,
                        (None, true, Some(Value::String(s))) => Value::String(escape(&s.chars().take(sz).collect::<String>())),
                        _ => Value::Null,
                    };
                    o.insert("snippet".into(), snip);
                }
                if !o.is_empty() {
                    out.insert(f.clone(), Value::Object(o));
                }
            }
        }
    }
    if id_prefix.is_some() && rf.is_none() {
        out.insert("id".into(), json!({"raw": id}));
    }
    // App Search always returns the document id, even when result_fields omits it.
    out.entry("id").or_insert_with(|| json!({"raw": id}));
    out.insert("_meta".into(), json!({"id": id, "engine": engine_name, "score": hit["_score"].as_f64().unwrap_or(0.0)}));
    Value::Object(out)
}

/// Convert ES aggregations into App Search facets.
pub fn facets(aggs: &Value, specs: &[(String, Vec<Value>)]) -> Value {
    let mut out = Map::new();
    for (field, list) in specs {
        let mut arr = vec![];
        for (i, s) in list.iter().enumerate() {
            let a = &aggs[format!("{field}__{i}")];
            let ty = s.get("type").and_then(|t| t.as_str()).unwrap_or("value");
            let data: Vec<Value> = a["buckets"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|b| {
                    if ty == "range" {
                        let mut o = Map::new();
                        for k in ["from", "to"] {
                            if let Some(v) = b.get(k) {
                                o.insert(k.into(), v.clone());
                            }
                        }
                        if let Some(n) = b.get("key").filter(|_| s.pointer("/ranges").map(|r| r.to_string().contains("\"name\"")).unwrap_or(false)) {
                            o.insert("name".into(), n.clone());
                        }
                        o.insert("count".into(), b["doc_count"].clone());
                        Value::Object(o)
                    } else {
                        let v = b.get("key_as_string").cloned().unwrap_or(b["key"].clone());
                        json!({"value": v, "count": b["doc_count"]})
                    }
                })
                .collect();
            let mut f = json!({"type": ty, "data": data});
            if let Some(n) = s.get("name") {
                f["name"] = n.clone();
            }
            arr.push(f);
        }
        out.insert(field.clone(), Value::Array(arr));
    }
    Value::Object(out)
}

/// Query suggestions: phrases (1-3 extra words) in matching documents that start with the query.
pub fn suggestions(q: &str, texts: &[String], size: usize) -> Vec<String> {
    let qt = tokens(q);
    if qt.is_empty() {
        return vec![];
    }
    let (head, last) = qt.split_at(qt.len() - 1);
    let last = &last[0];
    let mut by_len: Vec<Vec<String>> = vec![vec![], vec![], vec![], vec![]];
    for t in texts {
        let tk = tokens(t);
        for i in 0..tk.len() {
            if i + head.len() >= tk.len() || tk[i..i + head.len()] != *head {
                continue;
            }
            let j = i + head.len();
            if !tk[j].starts_with(last.as_str()) {
                continue;
            }
            for extra in 0..=3usize {
                if j + extra >= tk.len() {
                    break;
                }
                let s = tk[i..=j + extra].join(" ");
                if !by_len[extra].contains(&s) {
                    by_len[extra].push(s);
                }
            }
        }
    }
    let mut out: Vec<String> = vec![];
    for l in by_len {
        for s in l {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out.truncate(size);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn schema() -> Schema {
        serde_json::from_value(json!({"title": "text", "visitors": "number", "date_established": "date", "location": "geolocation", "states": "text"})).unwrap()
    }
    #[test]
    fn filter_translation() {
        let s = schema();
        let f = filter(&s, &json!({"all": [{"states": ["Utah", "Idaho"]}, {"visitors": {"from": 10, "to": 20}}], "none": {"title": "Zion"}})).unwrap();
        let t = f.to_string();
        assert!(t.contains("states.kw"));
        assert!(t.contains("\"visitors.num\":{\"gte\":10,\"lt\":20}"));
        assert!(t.contains("must_not"));
        assert!(filter(&s, &json!({"nope": "x"})).is_err());
    }
    #[test]
    fn suggest() {
        let texts = vec!["Grand Canyon".to_string(), "Black Canyon of the Gunnison".to_string(), "Carlsbad Caverns".to_string()];
        let s = suggestions("ca", &texts, 10);
        assert_eq!(s[0], "canyon");
        assert!(s.contains(&"carlsbad caverns".to_string()));
        assert!(s.contains(&"canyon of the gunnison".to_string()));
    }
    #[test]
    fn synonyms_expand() {
        let mut e = Engine::new("x", None, "default");
        e.synonyms.push(crate::model::SynSet { id: "syn-1".into(), synonyms: vec!["mountain".into(), "peak".into()] });
        let v = query_variants(&e, "Mountain lakes");
        assert!(v.contains(&"peak lakes".to_string()));
    }
}
