//! Env-driven configuration.
//!
//! Only the **Management API endpoint/token** and operational **cadence** knobs
//! come from the environment. Each Slurm cluster's connection details
//! (slurmrestd URL, version, user, JWT) and its switch live in the gateway's
//! settings, configured from the dashboard and fetched from the Management API
//! each loop (see `obleth_client::HttpObleth::sync_clusters`). Nothing
//! cluster-specific is compiled in.

use std::num::NonZeroU16;

#[derive(Debug, Clone)]
pub struct ProvisionerConfig {
    pub admin_base_url: String,
    pub admin_token: String,
    pub interval_secs: u64,
    pub health_timeout_secs: u64,
    /// Budget for the post-promotion warmup inference (each HTTP call). `0`
    /// disables warmup entirely. Generous by default: the point is to absorb a
    /// slow cold first token, which can take many seconds on a fresh replica.
    pub warmup_timeout_secs: u64,
    pub lost_retention_secs: i64,
    /// Self-heal: restart a `healthy` replica after this many net failing
    /// health-probe ticks while its Slurm job still reports RUNNING (a "zombie"
    /// job — allocation alive, inference server dead). The counter *decays* on a
    /// passing probe (see `plan::update_probe_failures`), so this is a sustained
    /// outage window, not a raw consecutive count: ticks start at a fixed rate,
    /// so at the default 15s interval 20 ticks is ~5 minutes of the server not
    /// answering at all (a tick that overruns the interval is logged). A single-
    /// threaded server (llama.cpp) that briefly misses a probe while busy and
    /// passes the next never accumulates toward it. `0` disables self-heal
    /// restarts. Restarts are capped at one per model per tick, the last
    /// serving replica is replaced surge-first rather than cancelled, and
    /// nothing restarts while every probe fails at once (a fault on the
    /// provisioner's own path to the nodes). The gateway's fresh,
    /// inference-based endpoint check is a separate zombie signal (see
    /// `plan::self_heal_candidates`).
    pub restart_after_failures: i64,
    /// Ports in each replica's window (`OBLETH_PORT_SPAN`): the launch script
    /// binds the first free one and the health probe tries them all.
    pub port_span: NonZeroU16,
    /// Slurm job lookups a tick runs at once. Each is one slurmrestd call;
    /// the bound keeps a large fleet from flooding slurmrestd.
    pub lookup_concurrency: usize,
    /// Job-name prefix used to tag and later find this gateway's jobs.
    pub job_name_prefix: String,
}

impl ProvisionerConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        fn req(k: &str) -> anyhow::Result<String> {
            std::env::var(k).map_err(|_| anyhow::anyhow!("missing env {k}"))
        }
        fn opt(k: &str, default: &str) -> String {
            std::env::var(k).unwrap_or_else(|_| default.to_string())
        }
        Ok(Self {
            admin_base_url: opt("OBLETH_ADMIN_BASE_URL", "http://localhost:9180"),
            admin_token: req("OBLETH_ADMIN_TOKEN")?,
            interval_secs: opt("OBLETH_PROVISIONER_INTERVAL_SECS", "15").parse()?,
            health_timeout_secs: opt("OBLETH_PROVISIONER_HEALTH_TIMEOUT_SECS", "5").parse()?,
            warmup_timeout_secs: opt("OBLETH_PROVISIONER_WARMUP_TIMEOUT_SECS", "600").parse()?,
            lost_retention_secs: opt("OBLETH_PROVISIONER_LOST_RETENTION_SECS", "900").parse()?,
            restart_after_failures: opt("OBLETH_PROVISIONER_RESTART_AFTER_FAILURES", "20")
                .parse()?,
            port_span: port_span(&opt("OBLETH_PORT_SPAN", "8"))?,
            lookup_concurrency: opt("OBLETH_PROVISIONER_LOOKUP_CONCURRENCY", "8")
                .parse::<usize>()?
                .max(1),
            job_name_prefix: opt("OBLETH_PROVISIONER_JOB_PREFIX", "obleth-"),
        })
    }
}

/// A replica's port window has at least one port and no more than there are.
fn port_span(v: &str) -> anyhow::Result<NonZeroU16> {
    v.trim().parse().map_err(|_| {
        anyhow::anyhow!("OBLETH_PORT_SPAN must be a number of ports from 1 to 65535, not `{v}`")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_apply_and_required_are_enforced() {
        // Required var present, optionals absent -> defaults.
        std::env::set_var("OBLETH_ADMIN_TOKEN", "t");
        let c = ProvisionerConfig::from_env().expect("config");
        assert_eq!(c.interval_secs, 15);
        assert_eq!(c.health_timeout_secs, 5);
        assert_eq!(c.warmup_timeout_secs, 600);
        assert_eq!(c.lost_retention_secs, 900);
        assert_eq!(c.restart_after_failures, 20);
        assert_eq!(c.lookup_concurrency, 8);
        assert_eq!(c.job_name_prefix, "obleth-");
        assert_eq!(c.port_span.get(), 8);
    }

    #[test]
    fn a_port_span_without_ports_is_refused_by_name() {
        for bad in ["0", "-1", "65536", "eight"] {
            let e = port_span(bad).unwrap_err().to_string();
            assert!(e.contains("OBLETH_PORT_SPAN"), "{bad}: {e}");
        }
        assert_eq!(port_span(" 1 ").unwrap().get(), 1);
        assert_eq!(port_span("65535").unwrap().get(), 65_535);
    }
}
