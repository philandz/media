//! Outbound gRPC (Life OS M7.5): identity, to know whether a caller belongs to a file's org, and
//! budget, to know whether a caller may read a budget a file is attached to.

use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tonic::Status;

use crate::pb::service::budget::budget_service_client::BudgetServiceClient;
use crate::pb::service::budget::CheckRoleRequest;

use crate::pb::service::identity::identity_service_client::IdentityServiceClient;
use crate::pb::service::identity::GetOrgRoleRequest;
use crate::pb::shared::organization::OrgRole;

/// Org membership lookups. Without an identity URL nobody but the uploader reads a file
/// (the behaviour before M7.5).
#[derive(Clone, Default)]
pub struct OrgMembers {
    inner: Option<IdentityServiceClient<Channel>>,
}

impl OrgMembers {
    /// Lazy channel: identity may start after media.
    pub fn connect_lazy(url: &str) -> anyhow::Result<Self> {
        let channel = Channel::from_shared(url.to_string())
            .map_err(|e| anyhow::anyhow!("invalid IDENTITY_GRPC_URL: {e}"))?
            .connect_lazy();
        Ok(Self {
            inner: Some(IdentityServiceClient::new(channel)),
        })
    }

    pub fn disabled() -> Self {
        Self::default()
    }

    pub async fn is_member(&self, user_id: &str, org_id: &str) -> Result<bool, Status> {
        let Some(client) = &self.inner else {
            return Ok(false);
        };
        let role = client
            .clone()
            .get_org_role(GetOrgRoleRequest {
                user_id: user_id.to_string(),
                org_id: org_id.to_string(),
            })
            .await?
            .into_inner()
            .role;
        Ok(!matches!(
            OrgRole::try_from(role).unwrap_or(OrgRole::OrNone),
            OrgRole::OrNone
        ))
    }
}

/// Budget roles. Without a budget URL nobody but the uploader reads a budget's files: failing
/// closed, since a private budget must stay with its members.
#[derive(Clone, Default)]
pub struct BudgetAccess {
    inner: Option<BudgetServiceClient<Channel>>,
}

impl BudgetAccess {
    /// Lazy channel: budget may start after media.
    pub fn connect_lazy(url: &str) -> anyhow::Result<Self> {
        let channel = Channel::from_shared(url.to_string())
            .map_err(|e| anyhow::anyhow!("invalid BUDGET_GRPC_URL: {e}"))?
            .connect_lazy();
        Ok(Self {
            inner: Some(BudgetServiceClient::new(channel)),
        })
    }

    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Whether `user_id` has any role on the budget (members, plus the org fallback of
    /// non-private budgets, as the budget service resolves it).
    pub async fn can_read(&self, user_id: &str, budget_id: &str) -> Result<bool, Status> {
        let Some(client) = &self.inner else {
            return Ok(false);
        };
        let mut req = tonic::Request::new(CheckRoleRequest {
            user_id: user_id.to_string(),
            budget_id: budget_id.to_string(),
        });
        let caller = MetadataValue::try_from(user_id)
            .map_err(|_| Status::invalid_argument("invalid user id"))?;
        req.metadata_mut().insert("x-user-id", caller);
        match client.clone().check_role(req).await {
            Ok(r) => Ok(r.into_inner().is_member),
            // An unknown budget reads as "no access", not as an error.
            Err(e) if e.code() == tonic::Code::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}
