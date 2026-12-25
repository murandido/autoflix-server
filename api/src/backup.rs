//! Há quanto tempo foi o último backup, para o app avisar quando ele para de acontecer.
use anyhow::Result;
use serde::Serialize;
use std::{io::ErrorKind, path::Path, time::Duration};

const DAY: u64 = 24 * 60 * 60;
/// Um ou outro dia perdido não é motivo de aviso.
const LATE: Duration = Duration::from_secs(3 * DAY);

#[derive(Serialize)]
pub struct Last { days: u64, late: bool }

/// `None` se este servidor nunca fez um. Quem marca é o `vps/backup.py`, pela data do arquivo.
pub async fn last(data: &Path) -> Result<Option<Last>> {
    let made = match tokio::fs::metadata(data.join("last-backup")).await {
        Ok(m) => m.modified()?,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let age = made.elapsed().unwrap_or_default();
    Ok(Some(Last { days: age.as_secs() / DAY, late: age > LATE }))
}
