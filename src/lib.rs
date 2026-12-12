//! barnraise: pool machines into one OpenAI-compatible LLM endpoint.
//!
//! One pool process routes whole requests to member agents; each agent enforces its owner's
//! rules in front of a local Ollama or llama.cpp server.

pub mod agent;
pub mod backend;
pub mod cli;
pub mod dashboard;
pub mod db;
pub mod discover;
pub mod idle;
pub mod pool;
pub mod util;
