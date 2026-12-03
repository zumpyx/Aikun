pub mod bigmodel_plan;
pub mod deepseek;
pub mod generic;
pub mod grok_build;
pub mod kimi_code;
pub mod minimax_code;
pub mod qoder;
pub mod registry;
pub mod workbuddy;
pub mod zai_plan;
pub mod zcode;

pub use registry::{adapter_for, registry};
