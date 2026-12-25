use super::*;

impl AnonGroupRepository {
    // ========================================================================
    // Group CRUD
    // ========================================================================

    /// Insert a new anonymous group.
    pub fn insert_group(&self, group: &AnonGroup) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        conn.execute(
            "INSERT OR REPLACE INTO anon_groups (id, name, owner_id, my_role, bootstrap_complete, created_at, updated_at, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                group.id.to_string(),
                group.name,
                group.owner_id.to_string(),
                group.my_role.to_i32(),
                group.bootstrap_complete as i32,
                group.created_at.to_rfc3339(),
                group.updated_at.to_rfc3339(),
                group.status.to_i32(),
            ],
        )?;
        Ok(())
    }

    /// Get an anonymous group by ID.
    pub fn get_group(&self, id: &AnonGroupId) -> Result<Option<AnonGroup>, StorageError> {
        let conn = self.db.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, my_role, bootstrap_complete, created_at, updated_at, status, owner_id
             FROM anon_groups WHERE id = ?1",
        )?;

        let result = stmt.query_row(params![id.to_string()], row_to_group);

        match result {
            Ok(group) => Ok(Some(group)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(StorageError::Database(e)),
        }
    }

    /// Update only the group name.
    pub fn update_group_name(&self, id: &AnonGroupId, name: &str) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        let now = chrono::Utc::now();
        let rows = conn.execute(
            "UPDATE anon_groups SET name = ?1, updated_at = ?2 WHERE id = ?3",
            params![name, now.to_rfc3339(), id.to_string()],
        )?;
        if rows == 0 {
            return Err(StorageError::NotFound(format!("AnonGroup {}", id)));
        }
        Ok(())
    }

    /// Record a new owner, and our own role after the hand-off.
    pub fn set_owner(
        &self,
        id: &AnonGroupId,
        owner: &UserId,
        my_role: crate::domain::anon_group::AnonGroupRole,
    ) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        let rows = conn.execute(
            "UPDATE anon_groups SET owner_id = ?1, my_role = ?2, updated_at = ?3 WHERE id = ?4",
            params![
                owner.to_string(),
                my_role.to_i32(),
                chrono::Utc::now().to_rfc3339(),
                id.to_string()
            ],
        )?;
        if rows == 0 {
            return Err(StorageError::NotFound(format!("AnonGroup {}", id)));
        }
        Ok(())
    }

    /// Atomically insert a newly-created group, its mailbox, and its owner
    /// member in one SQLite transaction. Any write failure rolls back every row
    /// so a failed creation never leaks a ghost group.
    pub(crate) fn initialize_owned_group(
        &self,
        group: &AnonGroup,
        mailbox: &AnonGroupMailbox,
        owner: &AnonGroupMember,
    ) -> Result<(), StorageError> {
        let mut conn = self.db.connection()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO anon_groups (id, name, owner_id, my_role, bootstrap_complete, created_at, updated_at, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                group.id.to_string(),
                group.name,
                group.owner_id.to_string(),
                group.my_role.to_i32(),
                group.bootstrap_complete as i32,
                group.created_at.to_rfc3339(),
                group.updated_at.to_rfc3339(),
                group.status.to_i32(),
            ],
        )?;
        tx.execute(
            "INSERT INTO anon_group_mailboxes (id, group_id, mailbox_public_key, mailbox_private_key, token_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                mailbox.id,
                mailbox.group_id.to_string(),
                mailbox.public_key.as_slice(),
                mailbox.private_key.as_slice(),
                mailbox.token_id,
                mailbox.created_at.to_rfc3339(),
                mailbox.expires_at.to_rfc3339(),
            ],
        )?;
        tx.execute(
            "INSERT INTO anon_group_members (id, group_id, user_id, role, mailbox_pk, joined_at, profile_key, display_name, avatar, device_id, is_active)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1)",
            params![
                owner.id,
                owner.group_id.to_string(),
                owner.user_id.to_string(),
                owner.role.to_i32(),
                owner.mailbox_pk.as_ref().map(|pk| pk.as_slice()),
                owner.joined_at.to_rfc3339(),
                owner.profile_key.as_ref().map(|pk| pk.as_slice()),
                owner.display_name,
                owner.avatar,
                owner.device_id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Best-effort rollback of a newly-created group and its timer metadata if
    /// post-insert initialization fails.
    pub(crate) fn rollback_owned_group(
        &self,
        id: &AnonGroupId,
        timer_setting_key: &str,
    ) -> Result<(), StorageError> {
        let mut conn = self.db.connection()?;
        let tx = conn.transaction()?;
        let id_str = id.to_string();
        tx.execute(
            "DELETE FROM messages WHERE conversation_id = ?1 AND conversation_type = 'anon_group'",
            params![id_str],
        )?;
        tx.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![timer_setting_key],
        )?;
        tx.execute("DELETE FROM anon_groups WHERE id = ?1", params![id_str])?;
        tx.commit()?;
        Ok(())
    }

    /// Delete an anonymous group.
    pub fn delete_group(&self, id: &AnonGroupId) -> Result<(), StorageError> {
        let mut conn = self.db.connection()?;
        let tx = conn.transaction()?;
        let id_str = id.to_string();
        let rows = tx.execute("DELETE FROM anon_groups WHERE id = ?1", params![id_str])?;
        if rows == 0 {
            return Err(StorageError::NotFound(format!("AnonGroup {}", id)));
        }
        super::super::section_repo::SectionRepository::delete_conversation_sidebar_state_with_conn(
            &tx,
            &id_str,
            &crate::domain::message::ConversationType::AnonGroup,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// List all anonymous groups.
    pub fn list_groups(&self) -> Result<Vec<AnonGroup>, StorageError> {
        let conn = self.db.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, my_role, bootstrap_complete, created_at, updated_at, status, owner_id
             FROM anon_groups ORDER BY updated_at DESC",
        )?;

        let mut rows = stmt.query([])?;
        super::super::repo_utils::collect_decoded_rows(&mut rows, "anonymous_group", |row| {
            row_to_group(row).map_err(StorageError::Database)
        })
    }
}
