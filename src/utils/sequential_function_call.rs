#![forbid(unsafe_code)]

/// Reserved compatibility helper type for user-proxy sequential function execution.
#[derive(Debug, Clone)]
pub struct UserProxyAgentSequentialFunctionExecution {
    pub name: String,
}

impl UserProxyAgentSequentialFunctionExecution {
    /// Upstream `__init__(*args, **kwargs)` — only `name` is read from kwargs.
    pub fn new(name: Option<&str>) -> Self {
        Self {
            name: name.unwrap_or("user_Proxy").to_string(),
        }
    }
}
