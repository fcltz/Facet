pub mod constants;
pub mod db;
pub mod error;
pub mod logger;
pub mod models;
pub mod paths;
pub mod secrets;

// Wave 2 module declarations (implemented by Wave 2 subagents)
pub mod archive;
pub mod browser;
pub mod cloud;
pub mod proxy;

// Wave 3 container & RPC
pub mod container;
pub mod rpc;
