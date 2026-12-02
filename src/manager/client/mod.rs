//! Outbound gRPC: identity, to know whether a caller belongs to a file's org (Life OS M7.5).

use tonic::transport::Channel;
use tonic::Status;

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
