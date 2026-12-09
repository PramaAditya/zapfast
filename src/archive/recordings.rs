//! Call recordings and ElevenLabs Scribe transcript metadata.

use std::collections::HashMap;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::Archive;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptStatus {
    #[default]
    None,
    Pending,
    Done,
    Failed,
}

impl TranscriptStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pending => "pending",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "done" => Self::Done,
            "failed" => Self::Failed,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingRow {
    pub id: String,
    pub chat_id: String,
    pub call_message_id: Option<String>,
    pub started_at: i64,
    pub duration_secs: u64,
    pub from_me: bool,
    pub has_video: bool,
    pub is_ai_call: bool,
    pub is_group: bool,
    pub audio_path: String,
    pub video_path: Option<String>,
    pub transcript_md_path: Option<String>,
    pub transcript_json_path: Option<String>,
    pub audio_size_bytes: u64,
    pub video_size_bytes: u64,
    pub transcript_status: TranscriptStatus,
    pub transcript_text: Option<String>,
    pub transcript_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedContactSummary {
    pub chat_id: String,
    pub count: u64,
    pub total_duration_secs: u64,
    pub latest_started_at: i64,
    pub has_video: bool,
}

const SELECT_COLUMNS: &str = "r.id, r.chat_id, r.call_message_id, r.started_at, r.duration_secs,
    r.from_me, r.has_video, r.is_ai_call, r.is_group, r.audio_path, r.video_path,
    r.transcript_md_path, r.transcript_json_path, r.audio_size_bytes, r.video_size_bytes,
    r.transcript_status, r.transcript_text, r.transcript_error";

fn row_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<RecordingRow> {
    let status_str: String = row.get(15)?;
    Ok(RecordingRow {
        id: row.get(0)?,
        chat_id: row.get(1)?,
        call_message_id: row.get(2)?,
        started_at: row.get(3)?,
        duration_secs: row.get::<_, i64>(4)?.max(0) as u64,
        from_me: row.get::<_, i64>(5)? != 0,
        has_video: row.get::<_, i64>(6)? != 0,
        is_ai_call: row.get::<_, i64>(7)? != 0,
        is_group: row.get::<_, i64>(8)? != 0,
        audio_path: row.get(9)?,
        video_path: row.get(10)?,
        transcript_md_path: row.get(11)?,
        transcript_json_path: row.get(12)?,
        audio_size_bytes: row.get::<_, i64>(13)?.max(0) as u64,
        video_size_bytes: row.get::<_, i64>(14)?.max(0) as u64,
        transcript_status: TranscriptStatus::from_db(&status_str),
        transcript_text: row.get(16)?,
        transcript_error: row.get(17)?,
    })
}

impl Archive {
    pub fn insert_recording(&self, row: &RecordingRow) -> anyhow::Result<()> {
        self.connection.execute(
            "INSERT INTO call_recordings (
                id, chat_id, call_message_id, started_at, duration_secs,
                from_me, has_video, is_ai_call, is_group, audio_path, video_path,
                transcript_md_path, transcript_json_path, audio_size_bytes, video_size_bytes,
                transcript_status, transcript_text, transcript_error
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                row.id,
                row.chat_id,
                row.call_message_id,
                row.started_at,
                row.duration_secs as i64,
                row.from_me as i64,
                row.has_video as i64,
                row.is_ai_call as i64,
                row.is_group as i64,
                row.audio_path,
                row.video_path,
                row.transcript_md_path,
                row.transcript_json_path,
                row.audio_size_bytes as i64,
                row.video_size_bytes as i64,
                row.transcript_status.as_str(),
                row.transcript_text,
                row.transcript_error,
            ],
        )?;
        Ok(())
    }

    pub fn get_recording(&self, id: &str) -> anyhow::Result<Option<RecordingRow>> {
        let sql = format!("SELECT {SELECT_COLUMNS} FROM call_recordings r WHERE r.id = ?1");
        let row = self
            .connection
            .query_row(&sql, params![id], row_from_sql)
            .optional()?;
        Ok(row)
    }

    pub fn list_recordings_for_chat(&self, chat_id: &str) -> anyhow::Result<Vec<RecordingRow>> {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM call_recordings r
             WHERE r.chat_id = ?1
             ORDER BY r.started_at DESC"
        );
        let mut stmt = self.connection.prepare(&sql)?;
        let rows = stmt
            .query_map(params![chat_id], row_from_sql)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_all_recordings(
        &self,
        chat_id: Option<&str>,
        has_video: Option<bool>,
        include_locked: bool,
        limit: usize,
    ) -> anyhow::Result<Vec<RecordingRow>> {
        let sql = format!(
            "SELECT {SELECT_COLUMNS}
             FROM call_recordings r
             LEFT JOIN chats c ON c.id = r.chat_id
             WHERE (?1 IS NULL OR r.chat_id = ?1)
               AND (?2 IS NULL OR r.has_video = ?2)
               AND (?3 = 1 OR COALESCE(c.locked, 0) = 0)
             ORDER BY r.started_at DESC
             LIMIT ?4"
        );
        let mut stmt = self.connection.prepare(&sql)?;
        let has_video_int = has_video.map(|b| b as i64);
        let rows = stmt
            .query_map(
                params![chat_id, has_video_int, include_locked as i64, limit as i64],
                row_from_sql,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_recorded_contacts_summary(
        &self,
        include_locked: bool,
    ) -> anyhow::Result<Vec<RecordedContactSummary>> {
        let mut stmt = self.connection.prepare(
            "SELECT r.chat_id,
                    COUNT(*),
                    COALESCE(SUM(r.duration_secs), 0),
                    MAX(r.started_at),
                    MAX(r.has_video)
             FROM call_recordings r
             LEFT JOIN chats c ON c.id = r.chat_id
             WHERE (?1 = 1 OR COALESCE(c.locked, 0) = 0)
             GROUP BY r.chat_id
             ORDER BY MAX(r.started_at) DESC",
        )?;
        let rows = stmt
            .query_map(params![include_locked as i64], |row| {
                Ok(RecordedContactSummary {
                    chat_id: row.get(0)?,
                    count: row.get::<_, i64>(1)?.max(0) as u64,
                    total_duration_secs: row.get::<_, i64>(2)?.max(0) as u64,
                    latest_started_at: row.get(3)?,
                    has_video: row.get::<_, i64>(4)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_recorded_call_message_ids(
        &self,
        chat_id: &str,
    ) -> anyhow::Result<HashMap<String, String>> {
        let mut stmt = self.connection.prepare(
            "SELECT call_message_id, id
             FROM call_recordings
             WHERE chat_id = ?1 AND call_message_id IS NOT NULL",
        )?;
        let mut map = HashMap::new();
        let rows = stmt.query_map(params![chat_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for pair in rows {
            let (msg_id, rec_id) = pair?;
            map.insert(msg_id, rec_id);
        }
        Ok(map)
    }

    pub fn update_recording_transcript(
        &self,
        id: &str,
        status: TranscriptStatus,
        md_path: Option<&str>,
        json_path: Option<&str>,
        text: Option<&str>,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        self.connection.execute(
            "UPDATE call_recordings
             SET transcript_status = ?2,
                 transcript_md_path = ?3,
                 transcript_json_path = ?4,
                 transcript_text = ?5,
                 transcript_error = ?6
             WHERE id = ?1",
            params![id, status.as_str(), md_path, json_path, text, error],
        )?;
        Ok(())
    }

    pub fn delete_recording(&self, id: &str) -> anyhow::Result<Option<RecordingRow>> {
        let existing = self.get_recording(id)?;
        if existing.is_some() {
            self.connection
                .execute("DELETE FROM call_recordings WHERE id = ?1", params![id])?;
        }
        Ok(existing)
    }

    pub fn repoint_recording_call_message(
        &self,
        chat_id: &str,
        old_msg_id: &str,
        new_msg_id: &str,
    ) -> anyhow::Result<()> {
        self.connection.execute(
            "UPDATE call_recordings
             SET call_message_id = ?3
             WHERE chat_id = ?1 AND call_message_id = ?2",
            params![chat_id, old_msg_id, new_msg_id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row(id: &str, chat_id: &str, started_at: i64, has_video: bool) -> RecordingRow {
        RecordingRow {
            id: id.to_string(),
            chat_id: chat_id.to_string(),
            call_message_id: Some(format!("call:{id}")),
            started_at,
            duration_secs: 42,
            from_me: true,
            has_video,
            is_ai_call: false,
            is_group: false,
            audio_path: format!("recordings/{id}.ogg"),
            video_path: if has_video {
                Some(format!("recordings/{id}.mp4"))
            } else {
                None
            },
            transcript_md_path: None,
            transcript_json_path: None,
            audio_size_bytes: 1024,
            video_size_bytes: if has_video { 4096 } else { 0 },
            transcript_status: TranscriptStatus::None,
            transcript_text: None,
            transcript_error: None,
        }
    }

    fn insert_chat(archive: &Archive, chat_id: &str, locked: bool) {
        archive
            .connection
            .execute(
                "INSERT INTO chats (id, name, kind, locked) VALUES (?1, ?2, 'individual', ?3)",
                params![chat_id, chat_id, locked as i64],
            )
            .unwrap();
    }

    #[test]
    fn insert_get_and_list_per_chat() {
        let archive = Archive::in_memory().unwrap();
        let r1 = sample_row("rec-1", "alice@s.whatsapp.net", 100, false);
        let r2 = sample_row("rec-2", "alice@s.whatsapp.net", 200, true);
        let r3 = sample_row("rec-3", "bob@s.whatsapp.net", 150, false);

        archive.insert_recording(&r1).unwrap();
        archive.insert_recording(&r2).unwrap();
        archive.insert_recording(&r3).unwrap();

        assert_eq!(archive.get_recording("rec-1").unwrap(), Some(r1.clone()));
        assert_eq!(archive.get_recording("missing").unwrap(), None);

        let alice_recs = archive
            .list_recordings_for_chat("alice@s.whatsapp.net")
            .unwrap();
        assert_eq!(alice_recs, vec![r2, r1]);
    }

    #[test]
    fn locked_chats_excluded_unless_include_locked() {
        let archive = Archive::in_memory().unwrap();
        insert_chat(&archive, "open@s.whatsapp.net", false);
        insert_chat(&archive, "secret@s.whatsapp.net", true);

        let r_open = sample_row("r-open", "open@s.whatsapp.net", 100, false);
        let r_secret = sample_row("r-secret", "secret@s.whatsapp.net", 200, true);
        archive.insert_recording(&r_open).unwrap();
        archive.insert_recording(&r_secret).unwrap();

        let unlocked = archive.list_all_recordings(None, None, false, 50).unwrap();
        assert_eq!(unlocked, vec![r_open.clone()]);

        let all = archive.list_all_recordings(None, None, true, 50).unwrap();
        assert_eq!(all, vec![r_secret.clone(), r_open]);

        let video_only = archive
            .list_all_recordings(None, Some(true), true, 50)
            .unwrap();
        assert_eq!(video_only, vec![r_secret]);
    }

    #[test]
    fn summary_grouping_and_locked_filtering() {
        let archive = Archive::in_memory().unwrap();
        insert_chat(&archive, "alice@s.whatsapp.net", false);
        insert_chat(&archive, "locked@s.whatsapp.net", true);

        archive
            .insert_recording(&sample_row("a1", "alice@s.whatsapp.net", 100, false))
            .unwrap();
        archive
            .insert_recording(&sample_row("a2", "alice@s.whatsapp.net", 300, true))
            .unwrap();
        archive
            .insert_recording(&sample_row("l1", "locked@s.whatsapp.net", 500, false))
            .unwrap();

        let unlocked_summary = archive.list_recorded_contacts_summary(false).unwrap();
        assert_eq!(
            unlocked_summary,
            vec![RecordedContactSummary {
                chat_id: "alice@s.whatsapp.net".to_string(),
                count: 2,
                total_duration_secs: 84,
                latest_started_at: 300,
                has_video: true,
            }]
        );

        let all_summary = archive.list_recorded_contacts_summary(true).unwrap();
        assert_eq!(all_summary.len(), 2);
        assert_eq!(all_summary[0].chat_id, "locked@s.whatsapp.net");
        assert_eq!(all_summary[1].chat_id, "alice@s.whatsapp.net");
    }

    #[test]
    fn call_message_ids_transcript_update_and_delete() {
        let archive = Archive::in_memory().unwrap();
        let mut r1 = sample_row("r1", "alice@s.whatsapp.net", 100, false);
        r1.call_message_id = Some("msg-1".to_string());
        let mut r2 = sample_row("r2", "alice@s.whatsapp.net", 200, false);
        r2.call_message_id = None;

        archive.insert_recording(&r1).unwrap();
        archive.insert_recording(&r2).unwrap();

        let ids = archive
            .list_recorded_call_message_ids("alice@s.whatsapp.net")
            .unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(ids.get("msg-1").map(String::as_str), Some("r1"));

        archive
            .update_recording_transcript(
                "r1",
                TranscriptStatus::Done,
                Some("r1.md"),
                Some("r1.json"),
                Some("hello world"),
                None,
            )
            .unwrap();
        let updated = archive.get_recording("r1").unwrap().unwrap();
        assert_eq!(updated.transcript_status, TranscriptStatus::Done);
        assert_eq!(updated.transcript_md_path.as_deref(), Some("r1.md"));
        assert_eq!(updated.transcript_json_path.as_deref(), Some("r1.json"));
        assert_eq!(updated.transcript_text.as_deref(), Some("hello world"));
        assert_eq!(updated.transcript_error, None);

        let deleted = archive.delete_recording("r1").unwrap();
        assert_eq!(deleted, Some(updated));
        assert_eq!(archive.get_recording("r1").unwrap(), None);
        assert_eq!(archive.delete_recording("r1").unwrap(), None);
    }

    #[test]
    fn repoint_recording_call_message_updates_matching_rows() {
        let archive = Archive::in_memory().unwrap();
        let mut row = sample_row("r1", "alice@s.whatsapp.net", 100, false);
        row.call_message_id = Some("call:local-1".to_string());
        archive.insert_recording(&row).unwrap();

        archive
            .repoint_recording_call_message(
                "alice@s.whatsapp.net",
                "call:local-1",
                "server-msg-42",
            )
            .unwrap();
        let ids = archive
            .list_recorded_call_message_ids("alice@s.whatsapp.net")
            .unwrap();
        assert_eq!(ids.get("server-msg-42").map(String::as_str), Some("r1"));
        assert!(!ids.contains_key("call:local-1"));
    }
}
