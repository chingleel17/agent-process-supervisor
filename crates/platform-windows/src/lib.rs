#![cfg(windows)]
//! Windows 平台實作。

pub mod command_resolution;
mod herdr_tree;
pub mod interrupt;
pub mod job_backend;
pub mod observer;
pub mod system;
