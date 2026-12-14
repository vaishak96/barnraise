//! barnraise: pool machines into one OpenAI-compatible LLM endpoint.
//!
//! One pool process routes whole requests to member agents; each agent enforces its owner's
//! rules in front of a local Ollama or llama.cpp server. Every pool-to-member hop is mutual
//! TLS 1.3 with pinned self-signed certificates.
#![forbid(unsafe_code)]

pub mod affinity;
pub mod agent;
pub mod app;
pub mod backend;
pub mod balance;
pub mod cli;
pub mod dashboard;
pub mod db;
pub mod discover;
pub mod fit;
pub mod guard;
pub mod idle;
pub mod joincode;
pub mod link;
pub mod metrics;
pub mod pod;
pub mod pod_service;
pub mod points;
pub mod pool;
pub mod profile;
pub mod queue;
pub mod serve;
pub mod shard;
pub mod standby;
pub mod tls;
pub mod tune;
pub mod tuner;
pub mod tuner_service;
pub mod util;
