//! Parking and unparking issues, the reconcile wake-up, and the approval list.

use crate::client::Client;
use crate::dto;
use crate::ops::Operation;
use crate::render;
use anyhow::Result;
use rmcp::schemars;
use serde::Deserialize;
use serde_json::Value;

// Each mutation renders the controller's ack with the `actor` it recorded. The acting identity
// is not a courtesy: a request that reached the controller without identity headers books the
// change to `anonymous`, and the ack is the only place that becomes visible before someone goes
// looking in the event log a week later.

#[derive(Debug, Clone, PartialEq, Eq, clap::Args, Deserialize, schemars::JsonSchema)]
pub struct Park {
    pub key: String,
    #[arg(long)]
    #[schemars(description = "Why. Required, and it lands in the event log against your name.")]
    pub reason: String,
    #[arg(long)]
    #[serde(default)]
    pub json: bool,
}

impl Operation for Park {
    type Output = dto::OverrideAck;

    async fn call(&self, c: &Client) -> Result<Value> {
        c.park(&self.key, &self.reason).await
    }

    fn render(&self, _c: &Client, ack: Self::Output) -> Result<String> {
        Ok(render::ack(
            "park",
            &ack.key,
            ack.actor.as_deref(),
            &format!("reason: {}", self.reason),
        ))
    }

    fn json(&self) -> bool {
        self.json
    }
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args, Deserialize, schemars::JsonSchema)]
pub struct Unpark {
    pub key: String,
    #[arg(long)]
    #[serde(default)]
    #[schemars(description = "Why it should run again.")]
    pub reason: Option<String>,
    #[arg(long)]
    #[serde(default)]
    pub json: bool,
}

impl Operation for Unpark {
    type Output = dto::OverrideAck;

    async fn call(&self, c: &Client) -> Result<Value> {
        c.unpark(&self.key, self.reason.as_deref()).await
    }

    fn render(&self, _c: &Client, ack: Self::Output) -> Result<String> {
        Ok(render::ack(
            "unpark",
            &ack.key,
            ack.actor.as_deref(),
            &self
                .reason
                .as_ref()
                .map(|r| format!("reason: {r}"))
                .unwrap_or_default(),
        ))
    }

    fn json(&self) -> bool {
        self.json
    }
}

/// `POST /api/reconcile` takes no key: it wakes the daemon's next full pass. Repeated calls
/// coalesce, and it returns before the pass runs.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args, Deserialize, schemars::JsonSchema)]
pub struct Reconcile {
    #[arg(long)]
    #[serde(default)]
    pub json: bool,
}

impl Operation for Reconcile {
    type Output = dto::ReconcileAck;

    async fn call(&self, c: &Client) -> Result<Value> {
        c.reconcile().await
    }

    fn render(&self, _c: &Client, ack: Self::Output) -> Result<String> {
        Ok(render::ack(
            "reconcile",
            "(all issues)",
            ack.actor.as_deref(),
            "the daemon will pick this up on its next pass; it does not block",
        ))
    }

    fn json(&self) -> bool {
        self.json
    }
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args, Deserialize, schemars::JsonSchema)]
pub struct Approvals {
    #[arg(long)]
    #[serde(default)]
    pub json: bool,
}

impl Operation for Approvals {
    type Output = dto::Approvals;

    async fn call(&self, c: &Client) -> Result<Value> {
        c.approvals().await
    }

    fn render(&self, _c: &Client, d: Self::Output) -> Result<String> {
        Ok(render::approvals(&d))
    }

    fn json(&self) -> bool {
        self.json
    }
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args, Deserialize, schemars::JsonSchema)]
pub struct Contracts {
    #[arg(long)]
    #[serde(default)]
    pub json: bool,
}

impl Operation for Contracts {
    type Output = dto::BrokerContracts;

    async fn call(&self, c: &Client) -> Result<Value> {
        c.contracts().await
    }

    fn render(&self, _c: &Client, list: Self::Output) -> Result<String> {
        Ok(render::contracts(&list))
    }

    fn json(&self) -> bool {
        self.json
    }
}
