-- Life OS M7.5: what a file is attached to, so reads follow that resource's permissions.
-- Additive only; existing rows keep NULL (uploader, or members of org_id).
ALTER TABLE media_uploads
    ADD COLUMN parent_type VARCHAR(16) NULL,
    ADD COLUMN parent_id VARCHAR(36) NULL;
ALTER TABLE media_files
    ADD COLUMN parent_type VARCHAR(16) NULL,
    ADD COLUMN parent_id VARCHAR(36) NULL,
    ADD INDEX idx_media_files_parent (parent_type, parent_id);
