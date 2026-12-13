use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SynSet {
    pub id: String,
    pub synonyms: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Curation {
    pub id: String,
    pub queries: Vec<String>,
    #[serde(default)]
    pub promoted: Vec<String>,
    #[serde(default)]
    pub hidden: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Engine {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub language: Option<String>,
    #[serde(default)]
    pub source_engines: Vec<String>,
    #[serde(default)]
    pub schema: Map<String, Value>,
    #[serde(default)]
    pub synonyms: Vec<SynSet>,
    #[serde(default)]
    pub curations: Vec<Curation>,
    #[serde(default)]
    pub search_settings: Option<Value>,
    #[serde(default)]
    pub created: u128,
}

impl Engine {
    pub fn new(name: &str, language: Option<String>, kind: &str) -> Self {
        Engine {
            name: name.into(),
            kind: kind.into(),
            language,
            created: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            ..Default::default()
        }
    }
    pub fn is_meta(&self) -> bool {
        self.kind == "meta"
    }
    pub fn repr(&self, document_count: u64) -> Value {
        if self.is_meta() {
            json!({"name": self.name, "type": "meta", "source_engines": self.source_engines, "document_count": document_count})
        } else {
            json!({"name": self.name, "type": self.kind, "language": self.language, "index_create_settings_override": {}, "document_count": document_count})
        }
    }
}

pub fn index_name(engine: &str) -> String {
    format!("appsearch-shim-e-{engine}")
}

pub fn valid_engine_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') && !n.starts_with('-')
}

const RESERVED: &[&str] = &["external_id", "engine_id", "highlight", "or", "and", "not", "any", "all", "none", "_meta", "_score"];

pub fn valid_field_name(n: &str) -> Result<(), String> {
    if RESERVED.contains(&n) {
        return Err(format!("Invalid field name: {n} is a reserved field name"));
    }
    if n.is_empty() || n.len() > 64 || !n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') || n.starts_with('_') {
        return Err(format!("Invalid field name: {n} must contain only lowercase letters, numbers, and underscores"));
    }
    Ok(())
}

pub fn index_body() -> Value {
    let mf = json!({
        "type": "text",
        "fields": {
            "kw": {"type": "keyword", "ignore_above": 2048},
            "stem": {"type": "text", "analyzer": "as_stem"},
            "prefix": {"type": "text", "analyzer": "as_prefix", "search_analyzer": "as_lower"},
            "num": {"type": "double", "ignore_malformed": true},
            "date": {"type": "date", "ignore_malformed": true},
            "geo": {"type": "geo_point", "ignore_malformed": true}
        }
    });
    json!({
        "settings": {"number_of_shards": 1, "number_of_replicas": 0, "analysis": {
            "filter": {
                "as_edge": {"type": "edge_ngram", "min_gram": 1, "max_gram": 20},
                "as_en_stem": {"type": "stemmer", "language": "english"}
            },
            "analyzer": {
                "as_lower": {"tokenizer": "standard", "filter": ["lowercase", "asciifolding"]},
                "as_stem": {"tokenizer": "standard", "filter": ["lowercase", "asciifolding", "as_en_stem"]},
                "as_prefix": {"tokenizer": "standard", "filter": ["lowercase", "asciifolding", "as_edge"]}
            }
        }},
        "mappings": {
            "date_detection": false,
            "numeric_detection": false,
            "dynamic_templates": [
                {"strings": {"match_mapping_type": "string", "mapping": mf}},
                {"longs": {"match_mapping_type": "long", "mapping": mf}},
                {"doubles": {"match_mapping_type": "double", "mapping": mf}}
            ],
            "properties": {"id": {"type": "keyword"}}
        }
    })
}
