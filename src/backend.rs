//! Talk to the local inference backend: Ollama (/api/tags, /api/ps) or llama.cpp llama-server.

use crate::fit::KvShape;
use crate::util::split_url;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// One installed model as the backend lists it.
pub struct Listed {
    pub name: String,
    /// File size in bytes, where the backend says.
    pub size: Option<u64>,
    pub digest: Option<String>,
}

/// One loaded model with what `/api/ps` says about it. Unknown optional fields stay `None`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LoadedModel {
    pub name: String,
    #[serde(default)]
    pub size: u64,
    /// Bytes in GPU memory; `None` when Ollama did not say.
    #[serde(default)]
    pub size_vram: Option<u64>,
    /// Requests running on it now (filled in by the agent, not by Ollama).
    #[serde(default)]
    pub in_flight: u32,
    #[serde(default)]
    pub context_length: Option<u32>,
    /// Seconds since the Unix epoch when the model unloads if nothing asks for it.
    #[serde(default)]
    pub expires_at: Option<f64>,
}

impl LoadedModel {
    /// Part of the model runs on the CPU: `size_vram` was reported and is under `size`. (Whether a
    /// machine without a GPU counts is for the caller to say.)
    pub fn spills(&self) -> bool {
        self.size_vram.is_some_and(|v| v < self.size)
    }

    pub(crate) fn from_ps(m: &Value) -> Option<Self> {
        Some(Self {
            name: m["name"].as_str()?.to_string(),
            size: m["size"].as_u64().unwrap_or(0),
            size_vram: m["size_vram"].as_u64(),
            in_flight: 0,
            context_length: m["context_length"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok()),
            expires_at: m["expires_at"]
                .as_str()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.timestamp() as f64),
        })
    }

    /// The `loaded_detail` of an agent's `/barnraise/info`; an agent that predates it gives none.
    pub fn from_info(info: &Value) -> Vec<Self> {
        serde_json::from_value(info["loaded_detail"].clone()).unwrap_or_default()
    }
}

pub struct Backend {
    pub url: String,
    kind: Mutex<String>,
    api_key: Option<String>,
    client: reqwest::Client,
    /// Model shapes by digest: a model's file never changes under the same digest.
    shapes: Mutex<HashMap<String, Option<KvShape>>>,
}

impl Backend {
    pub fn new(
        url: &str,
        kind: &str,
        api_key: Option<String>,
        client: reqwest::Client,
    ) -> Result<Self, String> {
        let url = url.trim_end_matches('/').to_string();
        split_url(&url)?;
        Ok(Self {
            url,
            kind: Mutex::new(kind.to_string()),
            api_key,
            client,
            shapes: Mutex::default(),
        })
    }

    pub fn kind(&self) -> String {
        self.kind.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut r = self
            .client
            .request(method, format!("{}{path}", self.url))
            .header("content-type", "application/json");
        if let Some(k) = &self.api_key {
            r = r.bearer_auth(k);
        }
        r
    }

    pub async fn get_json(&self, path: &str) -> Option<Value> {
        let r = self
            .request(reqwest::Method::GET, path)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .ok()?;
        if r.status() != 200 {
            return None;
        }
        r.json().await.ok()
    }

    /// Ollama if /api/tags answers, llama.cpp if /v1/models does; unknown stays "auto".
    pub async fn detect(&self) -> String {
        let k = self.kind();
        if k != "auto" {
            return k;
        }
        let found = if self.get_json("/api/tags").await.is_some() {
            "ollama"
        } else if self.get_json("/v1/models").await.is_some() {
            "llamacpp"
        } else {
            return k;
        };
        *self.kind.lock().unwrap_or_else(|e| e.into_inner()) = found.to_string();
        found.to_string()
    }

    /// Installed model names, or `None` when the backend is unreachable.
    pub async fn models(&self) -> Option<Vec<String>> {
        Some(self.listing().await?.into_iter().map(|m| m.name).collect())
    }

    /// Installed models with their file size in bytes where the backend says (Ollama `/api/tags`
    /// `size`, llama-server `/v1/models` `meta.size`).
    pub async fn listing(&self) -> Option<Vec<Listed>> {
        let (path, key) = if self.detect().await == "ollama" {
            ("/api/tags", ("models", "name"))
        } else {
            ("/v1/models", ("data", "id"))
        };
        let d = self.get_json(path).await?;
        Some(
            d[key.0]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|m| {
                            let size = m["size"].as_u64().or_else(|| m["meta"]["size"].as_u64());
                            let digest = m["digest"].as_str().map(String::from);
                            m[key.1].as_str().map(|n| Listed {
                                name: n.to_string(),
                                size,
                                digest,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        )
    }

    /// Models already in memory. llama-server serves one model, always loaded.
    pub async fn loaded(&self, installed: &[String]) -> Vec<String> {
        if self.kind() == "ollama" {
            self.loaded_detail()
                .await
                .into_iter()
                .map(|m| m.name)
                .collect()
        } else {
            installed.to_vec()
        }
    }

    /// Loaded models with size, memory on the GPU, context and unload time (Ollama only; llama-server gives none).
    pub async fn loaded_detail(&self) -> Vec<LoadedModel> {
        if self.kind() != "ollama" {
            return vec![];
        }
        let d = self.get_json("/api/ps").await.unwrap_or(Value::Null);
        d["models"]
            .as_array()
            .map(|a| a.iter().filter_map(LoadedModel::from_ps).collect())
            .unwrap_or_default()
    }

    /// Cache shape of an Ollama model from `/api/show`, asked once per digest.
    pub async fn shape(&self, model: &str, digest: &str) -> Option<KvShape> {
        if let Some(s) = self
            .shapes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(digest)
        {
            return *s;
        }
        let r = self
            .request(reqwest::Method::POST, "/api/show")
            .timeout(Duration::from_secs(3))
            .json(&serde_json::json!({"model": model}))
            .send()
            .await
            .ok()?;
        if r.status() != 200 {
            return None;
        }
        let shape = parse_shape(&r.json().await.ok()?);
        self.shapes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(digest.to_string(), shape);
        shape
    }

    /// Ollama `POST /api/pull`: `on_progress(completed, total)` is called as layers download,
    /// both summed over every digest seen so far. Dropping this future closes the connection.
    pub async fn pull(
        &self,
        model: &str,
        mut on_progress: impl FnMut(u64, u64),
    ) -> Result<(), String> {
        let mut r = self
            .request(reqwest::Method::POST, "/api/pull")
            .json(&serde_json::json!({"model": model, "stream": true}))
            .send()
            .await
            .map_err(|e| format!("backend unreachable: {e}"))?;
        if !r.status().is_success() {
            return Err(format!("backend answered {}", r.status()));
        }
        let mut layers: HashMap<String, (u64, u64)> = HashMap::new();
        let mut buf = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(|e| e.to_string())? {
            buf.extend_from_slice(&chunk);
            while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=i).collect();
                let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                if let Some(e) = v["error"].as_str() {
                    return Err(e.to_string());
                }
                if v["status"] == "success" {
                    return Ok(());
                }
                if let (Some(d), Some(t)) = (v["digest"].as_str(), v["total"].as_u64()) {
                    layers.insert(d.to_string(), (v["completed"].as_u64().unwrap_or(0), t));
                    on_progress(
                        layers.values().map(|l| l.0).sum(),
                        layers.values().map(|l| l.1).sum(),
                    );
                }
            }
        }
        Err("the backend ended the download early".into())
    }
}

/// `model_info` keys are prefixed by the architecture, for example `llama.block_count`.
fn parse_shape(show: &Value) -> Option<KvShape> {
    let info = &show["model_info"];
    let arch = info["general.architecture"].as_str()?;
    let get = |k: &str| info[format!("{arch}.{k}")].as_u64().map(|n| n as u32);
    let heads = get("attention.head_count")?;
    Some(KvShape {
        layers: get("block_count")?,
        kv_heads: get("attention.head_count_kv").unwrap_or(heads),
        head_dim: get("attention.key_length")
            .or_else(|| get("embedding_length")?.checked_div(heads))?,
    })
}
