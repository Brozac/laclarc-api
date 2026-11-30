//! CJ sandbox flag — `CJ_SANDBOX_MODE` plain var ("true"/"false", len 4 in prod).

pub fn is_sandbox(env: &worker::Env) -> bool {
    crate::config::var(env, "CJ_SANDBOX_MODE")
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}
