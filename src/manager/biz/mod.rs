#![allow(clippy::result_large_err)]
pub mod token;

use chrono::{Datelike, Utc};
use tonic::Status;
use uuid::Uuid;

use crate::manager::client::{BudgetAccess, OrgMembers};
use crate::manager::repository::{
    CreateFileParams, CreateUploadParams, MediaFileRow, MediaRepository,
};
use crate::manager::storage::MediaStorage;
use crate::manager::validate::{validate_content_type, validate_file_name, validate_size};
use crate::pb::common::base::{Base, BaseStatus};
use crate::pb::shared::media::{MediaFile, MediaFileStatus, MediaUploadStatus};

// ---------------------------------------------------------------------------
// Output types
// ---------------------------------------------------------------------------

pub struct InitUploadOutput {
    pub upload_id: String,
    pub file_id: String,
    pub bucket: String,
    pub object_key: String,
    pub presigned_url: String,
    pub expires_at: i64,
    pub content_type: String,
}

pub struct CompleteUploadOutput {
    pub file_id: String,
    pub status: String,
    pub object_key: String,
    pub bucket: String,
    pub etag: String,
    pub confirmed_size: u64,
    pub public_url: String,
}

pub struct FileOutput {
    pub file_id: String,
    pub bucket: String,
    pub object_key: String,
    pub content_type: String,
    pub original_name: String,
    pub size: u64,
    pub status: String,
    pub org_id: String,
    pub created_at: i64,
    pub public_url: String,
}

pub struct ListFilesOutput {
    pub files: Vec<FileOutput>,
    pub total: u32,
}

pub struct FileDownloadUrlOutput {
    pub file_id: String,
    pub download_url: String,
    pub expires_at: i64,
}

pub struct PublicObjectOutput {
    pub object_key: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Output helpers
// ---------------------------------------------------------------------------

impl CompleteUploadOutput {
    pub fn upload_status_enum(&self) -> i32 {
        match self.status.as_str() {
            "ready" => MediaUploadStatus::MusReady as i32,
            "uploading" => MediaUploadStatus::MusUploading as i32,
            "failed" => MediaUploadStatus::MusFailed as i32,
            "expired" => MediaUploadStatus::MusExpired as i32,
            "init" => MediaUploadStatus::MusInit as i32,
            _ => MediaUploadStatus::MusNone as i32,
        }
    }
}

impl FileOutput {
    pub fn to_proto(&self, created_by: &str) -> MediaFile {
        let status = match self.status.as_str() {
            "ready" => MediaFileStatus::MfsReady as i32,
            "deleted" => MediaFileStatus::MfsDeleted as i32,
            _ => MediaFileStatus::MfsNone as i32,
        };

        MediaFile {
            base: Some(Base {
                id: self.file_id.clone(),
                created_at: self.created_at,
                updated_at: self.created_at,
                deleted_at: 0,
                created_by: created_by.to_string(),
                updated_by: created_by.to_string(),
                owner_id: created_by.to_string(),
                status: BaseStatus::BsActive as i32,
            }),
            bucket: self.bucket.clone(),
            object_key: self.object_key.clone(),
            content_type: self.content_type.clone(),
            size: self.size as i64,
            etag: String::new(),
            file_status: status,
            org_id: self.org_id.clone(),
            original_name: self.original_name.clone(),
            public_url: self.public_url.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// MediaBiz
// ---------------------------------------------------------------------------

pub struct MediaBiz {
    repo: MediaRepository,
    config: philand_configs::MediaServiceConfig,
    storage: MediaStorage,
    /// Internal storage client pointing directly at Garage (bypasses CDN/tunnel).
    internal_storage: MediaStorage,
    /// Who belongs to which org: files of an org are readable by its members.
    orgs: OrgMembers,
    /// Budget roles: files attached to a budget are readable by those who can read the budget.
    budgets: BudgetAccess,
}

/// What a file is attached to (Life OS M7.5). Reads follow the parent's permissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parent {
    /// A budget: readers need a role on it, so a private budget's receipts stay with its members.
    Budget(String),
    /// A planner item (shared with the whole org, ADR-0001): readers must be org members.
    Item(String),
}

impl Parent {
    pub fn kind(&self) -> &'static str {
        match self {
            Parent::Budget(_) => "budget",
            Parent::Item(_) => "item",
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Parent::Budget(id) | Parent::Item(id) => id,
        }
    }

    /// From the request fields; both empty = no parent.
    pub fn parse(kind: &str, id: &str, org_id: Option<&str>) -> Result<Option<Self>, Status> {
        let (kind, id) = (kind.trim(), id.trim());
        if kind.is_empty() && id.is_empty() {
            return Ok(None);
        }
        if id.is_empty()
            || id.len() > 36
            || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(Status::invalid_argument("parent_id must be an id"));
        }
        match kind {
            "budget" => Ok(Some(Parent::Budget(id.to_string()))),
            "item" if org_id.is_some_and(|o| !o.is_empty()) => {
                Ok(Some(Parent::Item(id.to_string())))
            }
            "item" => Err(Status::invalid_argument("an item's file needs org_id")),
            _ => Err(Status::invalid_argument(
                "parent_type must be budget or item",
            )),
        }
    }

    /// From a stored row; an unknown stored kind is treated as no access for others.
    fn from_row(kind: Option<&str>, id: Option<&str>) -> Option<Result<Self, ()>> {
        match (kind, id) {
            (Some("budget"), Some(id)) => Some(Ok(Parent::Budget(id.to_string()))),
            (Some("item"), Some(id)) => Some(Ok(Parent::Item(id.to_string()))),
            (None, _) | (Some(""), _) => None,
            _ => Some(Err(())),
        }
    }
}

/// Reading a file (and getting a download URL): its uploader, or someone who may read what the
/// file belongs to — the parent budget or item when it has one, else the org it was uploaded to
/// (ADR-0001: an org is a shared workspace). Deleting stays with the uploader.
pub fn read_allowed(created_by: &str, user_id: &str, parent_access: bool) -> bool {
    created_by == user_id || parent_access
}

impl MediaBiz {
    pub async fn new(
        repo: MediaRepository,
        config: philand_configs::MediaServiceConfig,
    ) -> Result<Self, Status> {
        let s3_cfg = philand_storage::S3Config {
            endpoint: config.s3_endpoint.clone(),
            region: config.s3_region.clone(),
            access_key: config.s3_access_key.clone(),
            secret_key: config.s3_secret_key.clone(),
            bucket: config.s3_bucket.clone(),
            force_path_style: config.s3_force_path_style,
        };

        let storage = MediaStorage::new(s3_cfg)
            .await
            .map_err(Self::map_internal_error)?;

        // Internal storage uses the direct endpoint (bypasses CDN/tunnel) for HEAD checks.
        let internal_s3_cfg = philand_storage::S3Config {
            endpoint: config.s3_internal_endpoint.clone(),
            region: config.s3_region.clone(),
            access_key: config.s3_access_key.clone(),
            secret_key: config.s3_secret_key.clone(),
            bucket: config.s3_bucket.clone(),
            force_path_style: config.s3_force_path_style,
        };
        let internal_storage = MediaStorage::new(internal_s3_cfg)
            .await
            .map_err(Self::map_internal_error)?;

        Ok(Self {
            repo,
            config,
            storage,
            internal_storage,
            orgs: OrgMembers::disabled(),
            budgets: BudgetAccess::disabled(),
        })
    }

    /// Lets org members read the org's files (see [`read_allowed`]).
    pub fn with_org_members(mut self, orgs: OrgMembers) -> Self {
        self.orgs = orgs;
        self
    }

    /// Lets those who can read a budget read its files (see [`read_allowed`]).
    pub fn with_budget_access(mut self, budgets: BudgetAccess) -> Self {
        self.budgets = budgets;
        self
    }

    async fn org_member(&self, user_id: &str, org_id: Option<&str>) -> Result<bool, Status> {
        match org_id {
            Some(org) if !org.is_empty() => self.orgs.is_member(user_id, org).await,
            _ => Ok(false),
        }
    }

    /// Whether someone other than the uploader may read the file.
    async fn parent_access(&self, row: &MediaFileRow, user_id: &str) -> Result<bool, Status> {
        match Parent::from_row(row.parent_type.as_deref(), row.parent_id.as_deref()) {
            Some(Ok(Parent::Budget(budget_id))) => self.budgets.can_read(user_id, &budget_id).await,
            Some(Ok(Parent::Item(_))) => self.org_member(user_id, row.org_id.as_deref()).await,
            Some(Err(())) => Ok(false),
            None => self.org_member(user_id, row.org_id.as_deref()).await,
        }
    }

    async fn check_read(&self, row: &MediaFileRow, user_id: &str) -> Result<(), Status> {
        let access = row.created_by != user_id && self.parent_access(row, user_id).await?;
        if read_allowed(&row.created_by, user_id, access) {
            Ok(())
        } else {
            Err(Status::permission_denied("file does not belong to caller"))
        }
    }

    pub fn verify_token_subject(&self, token: &str) -> Result<String, Status> {
        let claims = token::decode_claims(&self.config.jwt_secret, token)?;
        Ok(claims.sub)
    }

    pub async fn init_upload(
        &self,
        user_id: &str,
        file_name: String,
        content_type: String,
        size: u64,
        org_id: Option<String>,
        parent: Option<Parent>,
    ) -> Result<InitUploadOutput, Status> {
        validate_file_name(&file_name)?;
        validate_content_type(&self.config.allowed_content_type_prefixes, &content_type)?;
        validate_size(self.config.max_file_size_bytes, size)?;

        // Only attach to what the uploader can read: otherwise a file could be planted where
        // its readers are someone else's.
        let allowed = match &parent {
            Some(Parent::Budget(budget_id)) => self.budgets.can_read(user_id, budget_id).await?,
            Some(Parent::Item(_)) => self.org_member(user_id, org_id.as_deref()).await?,
            None => true,
        };
        if !allowed {
            return Err(Status::permission_denied(
                "caller cannot read the resource the file is attached to",
            ));
        }

        let upload_id = Uuid::new_v4().to_string();
        let file_id = Uuid::new_v4().to_string();
        let object_key = self.build_object_key(user_id, &file_id, &file_name);
        let now = Utc::now();

        let signed = self
            .storage
            .presign_put(
                &object_key,
                self.config.upload_url_ttl_seconds,
                now.timestamp(),
            )
            .map_err(Self::map_internal_error)?;

        self.repo
            .insert_upload(CreateUploadParams {
                id: &upload_id,
                file_id: &file_id,
                bucket: self.storage.bucket(),
                object_key: &object_key,
                original_name: &file_name,
                content_type: &content_type,
                declared_size: size as i64,
                status: "init",
                created_by: user_id,
                org_id: org_id.as_deref(),
                parent_type: parent.as_ref().map(Parent::kind),
                parent_id: parent.as_ref().map(Parent::id),
                expires_at: now
                    + chrono::Duration::seconds(self.config.upload_url_ttl_seconds as i64),
            })
            .await
            .map_err(Self::map_internal_error)?;

        Ok(InitUploadOutput {
            upload_id,
            file_id,
            bucket: self.storage.bucket().to_string(),
            object_key,
            presigned_url: signed.url,
            expires_at: signed.expires_at,
            content_type,
        })
    }

    pub async fn complete_upload(
        &self,
        user_id: &str,
        upload_id: String,
    ) -> Result<CompleteUploadOutput, Status> {
        let upload = self
            .repo
            .get_upload_by_id(&upload_id)
            .await
            .map_err(Self::map_internal_error)?
            .ok_or_else(|| Status::not_found("upload not found"))?;

        if upload.created_by != user_id {
            return Err(Status::permission_denied(
                "upload does not belong to caller",
            ));
        }

        if upload.status == "ready" {
            let public_url = self.build_public_url(&upload.bucket, &upload.object_key);
            return Ok(CompleteUploadOutput {
                file_id: upload.file_id,
                status: "ready".to_string(),
                object_key: upload.object_key,
                bucket: upload.bucket,
                etag: String::new(),
                confirmed_size: upload.uploaded_size.unwrap_or(0).max(0) as u64,
                public_url,
            });
        }

        if upload.expires_at < Utc::now() {
            return Err(Status::failed_precondition("upload has expired"));
        }

        let (object_size, etag) = self.verify_object_exists(&upload.object_key).await?;

        self.repo
            .insert_file(CreateFileParams {
                id: &upload.file_id,
                bucket: &upload.bucket,
                object_key: &upload.object_key,
                original_name: &upload.original_name,
                content_type: &upload.content_type,
                size: object_size as i64,
                etag: &etag,
                status: "ready",
                created_by: user_id,
                org_id: upload.org_id.as_deref(),
                parent_type: upload.parent_type.as_deref(),
                parent_id: upload.parent_id.as_deref(),
            })
            .await
            .map_err(Self::map_internal_error)?;

        self.repo
            .mark_upload_ready(&upload.id, object_size as i64)
            .await
            .map_err(Self::map_internal_error)?;

        let public_url = self.build_public_url(&upload.bucket, &upload.object_key);
        Ok(CompleteUploadOutput {
            file_id: upload.file_id,
            status: "ready".to_string(),
            object_key: upload.object_key,
            bucket: upload.bucket,
            etag,
            confirmed_size: object_size,
            public_url,
        })
    }

    pub async fn get_file(&self, user_id: &str, file_id: String) -> Result<FileOutput, Status> {
        let row = self
            .repo
            .get_file_by_id(&file_id)
            .await
            .map_err(Self::map_internal_error)?
            .ok_or_else(|| Status::not_found("file not found"))?;

        self.check_read(&row, user_id).await?;

        Ok(map_file_row(row, &self.config.s3_public_base_url))
    }

    pub async fn list_files(
        &self,
        user_id: &str,
        org_id: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<ListFilesOutput, Status> {
        let (rows, total) = self
            .repo
            .list_files_by_user(user_id, org_id, limit, offset)
            .await
            .map_err(Self::map_internal_error)?;

        Ok(ListFilesOutput {
            files: rows
                .into_iter()
                .map(|r| map_file_row(r, &self.config.s3_public_base_url))
                .collect(),
            total,
        })
    }

    pub async fn delete_file(&self, user_id: &str, file_id: String) -> Result<(), Status> {
        let row = self
            .repo
            .get_file_by_id(&file_id)
            .await
            .map_err(Self::map_internal_error)?
            .ok_or_else(|| Status::not_found("file not found"))?;

        if row.created_by != user_id {
            return Err(Status::permission_denied("file does not belong to caller"));
        }

        self.repo
            .soft_delete_file(&file_id)
            .await
            .map_err(Self::map_internal_error)?;

        Ok(())
    }

    pub async fn get_file_download_url(
        &self,
        user_id: &str,
        file_id: String,
    ) -> Result<FileDownloadUrlOutput, Status> {
        let row = self
            .repo
            .get_file_by_id(&file_id)
            .await
            .map_err(Self::map_internal_error)?
            .ok_or_else(|| Status::not_found("file not found"))?;

        self.check_read(&row, user_id).await?;

        let now = Utc::now().timestamp();
        let signed = self
            .storage
            .presign_get(&row.object_key, self.config.download_url_ttl_seconds, now)
            .map_err(Self::map_internal_error)?;

        Ok(FileDownloadUrlOutput {
            file_id: row.id,
            download_url: signed.url,
            expires_at: signed.expires_at,
        })
    }

    pub async fn get_public_object_by_key(
        &self,
        object_key: &str,
    ) -> Result<PublicObjectOutput, Status> {
        let normalized = object_key.trim_start_matches('/');
        let maybe_row = self
            .repo
            .get_file_by_object_key(normalized)
            .await
            .map_err(Self::map_internal_error)?;

        if let Some(row) = maybe_row {
            if row.status != "ready" {
                return Err(Status::failed_precondition("file not ready"));
            }
        }

        let (bytes, content_type) = self
            .internal_storage
            .get_object_bytes(normalized)
            .await
            .map_err(Self::map_internal_error)?;

        Ok(PublicObjectOutput {
            object_key: normalized.to_string(),
            content_type,
            bytes,
        })
    }

    // ---------------------------------------------------------------------------
    // Private helpers
    // ---------------------------------------------------------------------------

    fn build_public_url(&self, bucket: &str, object_key: &str) -> String {
        let base = self.config.s3_public_base_url.trim_end_matches('/');
        let key = object_key.trim_start_matches('/');
        format!("{}/{}/{}", base, bucket, key)
    }

    fn build_object_key(&self, user_id: &str, file_id: &str, file_name: &str) -> String {
        let now = Utc::now();
        let safe_name: String = file_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!(
            "media/{}/{:04}/{:02}/{:02}/{}/{}",
            user_id,
            now.year(),
            now.month(),
            now.day(),
            file_id,
            safe_name
        )
    }

    async fn verify_object_exists(&self, object_key: &str) -> Result<(u64, String), Status> {
        self.internal_storage
            .head_object(object_key)
            .await
            .map_err(|_| Status::failed_precondition("uploaded object not found in S3"))
    }

    fn map_internal_error(error: impl ToString) -> Status {
        Status::internal(error.to_string())
    }
}

fn map_file_row(row: MediaFileRow, public_base_url: &str) -> FileOutput {
    let key = row.object_key.trim_start_matches('/');
    let public_url = format!(
        "{}/{}/{}",
        public_base_url.trim_end_matches('/'),
        row.bucket,
        key
    );
    FileOutput {
        file_id: row.id,
        bucket: row.bucket,
        object_key: row.object_key,
        content_type: row.content_type,
        original_name: row.original_name,
        size: row.size.max(0) as u64,
        status: row.status,
        org_id: row.org_id.unwrap_or_default(),
        created_at: row.created_at.timestamp(),
        public_url,
    }
}

#[cfg(test)]
mod read_tests {
    use super::{read_allowed, Parent};

    #[test]
    fn parents_parse_and_need_the_right_context() {
        assert_eq!(Parent::parse("", "", None).unwrap(), None);
        assert_eq!(
            Parent::parse("budget", "b-1", None).unwrap(),
            Some(Parent::Budget("b-1".into()))
        );
        assert_eq!(
            Parent::parse(" item ", "i-1", Some("org-1")).unwrap(),
            Some(Parent::Item("i-1".into()))
        );
        // An item file is read by org members, so it needs the org.
        assert!(Parent::parse("item", "i-1", None).is_err());
        assert!(Parent::parse("note", "n-1", Some("org-1")).is_err());
        assert!(Parent::parse("budget", "", None).is_err());
        assert!(Parent::parse("budget", "../x", None).is_err());
        assert!(Parent::parse("", "b-1", None).is_err());
    }

    #[test]
    fn stored_parents_and_unknown_kinds() {
        assert_eq!(Parent::from_row(None, None), None);
        assert_eq!(
            Parent::from_row(Some("budget"), Some("b")),
            Some(Ok(Parent::Budget("b".into())))
        );
        // Unknown kind: nobody but the uploader.
        assert_eq!(Parent::from_row(Some("trip"), Some("t")), Some(Err(())));
    }

    #[test]
    fn uploader_or_org_member_reads() {
        assert!(read_allowed("u1", "u1", false));
        assert!(read_allowed("u1", "u2", true));
        assert!(!read_allowed("u1", "u2", false));
    }
}
