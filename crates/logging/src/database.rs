//! The log as an SQLite database, kept beside the ADIF file. It answers
//! questions about recent contacts quickly, whatever the size of the log.

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, params};

use crate::logbook::{Logbook, read_adif};
use crate::{Qso, Utc};

const CREATE: &str = "
    CREATE TABLE contacts (
        id        INTEGER PRIMARY KEY,
        date_time TEXT NOT NULL, -- start of the contact in UTC: 2027-01-31 23:59:59
        callsign  TEXT NOT NULL,
        band      TEXT NOT NULL, -- 20m
        frequency REAL NOT NULL, -- MHz
        mode      TEXT NOT NULL, -- FT8
        grid      TEXT NOT NULL,
        adif      TEXT NOT NULL, -- the whole record, as in the ADIF file
        pota_session INTEGER     -- the operator's number for a POTA activation, if any
    );
    CREATE INDEX contacts_by_time ON contacts (date_time);
    PRAGMA user_version = 2;
";

/// Changes a database made by version 1.1.0.
const ADD_POTA_SESSION: &str = "
    ALTER TABLE contacts ADD COLUMN pota_session INTEGER;
    PRAGMA user_version = 2;
";

pub struct Database {
    connection: Connection,
}

fn error(e: rusqlite::Error) -> io::Error {
    io::Error::other(e.to_string())
}

/// "2027-01-31 23:59:59", which sorts by time and which SQLite understands.
fn date_time(t: Utc) -> String {
    let (d, t) = (t.date(), t.time());
    format!("{}-{}-{} {}:{}:{}", &d[..4], &d[4..6], &d[6..], &t[..2], &t[2..4], &t[4..])
}

fn insert(connection: &Connection, q: &Qso, adif: &str, pota_session: Option<i64>) -> rusqlite::Result<()> {
    let mhz = q.freq_hz as f64 / 1e6;
    connection.execute(
        "INSERT INTO contacts (date_time, callsign, band, frequency, mode, grid, adif, pota_session) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![date_time(q.start), q.call, q.band, mhz, q.mode, q.grid, adif, pota_session],
    )?;
    Ok(())
}

impl Database {
    /// Open the database. If it does not exist yet, make it from the contacts
    /// in the ADIF file, and return how many there were.
    pub fn open(file: &Path, adif: &Logbook) -> io::Result<(Database, Option<usize>)> {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let mut connection = Connection::open(file).map_err(error)?;
        // Another program may be using it, but do not hold up the radio for long.
        connection.busy_timeout(Duration::from_millis(250)).map_err(error)?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(error)?;
        let mut copied = None;
        match version {
            0 => {
                let contacts = adif.contacts()?;
                // All or nothing, so a failure leaves it to be done next time.
                let all = connection.transaction().map_err(error)?;
                all.execute_batch(CREATE).map_err(error)?;
                for (q, text) in &contacts {
                    insert(&all, q, text, None).map_err(error)?;
                }
                all.commit().map_err(error)?;
                copied = Some(contacts.len());
            }
            1 => {
                let all = connection.transaction().map_err(error)?;
                all.execute_batch(ADD_POTA_SESSION).map_err(error)?;
                all.commit().map_err(error)?;
            }
            2 => {}
            _ => return Err(io::Error::other("it was made by a newer version of this program")),
        }
        Ok((Database { connection }, copied))
    }

    /// Add a contact, with the number of the POTA session it belongs to, if any.
    pub fn add(&self, q: &Qso, pota_session: Option<i64>) -> io::Result<()> {
        insert(&self.connection, q, &q.to_adif(), pota_session).map_err(error)
    }

    /// The contacts of a POTA session, oldest first, each with its ADIF record.
    pub fn pota_session(&self, session: i64) -> io::Result<Vec<(Qso, String)>> {
        let read = || {
            let mut query = self.connection.prepare("SELECT adif FROM contacts WHERE pota_session = ? ORDER BY date_time, id")?;
            let rows = query.query_map([session], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()
        };
        read()
            .map_err(error)?
            .iter()
            .map(|text| read_adif(text.as_bytes()).pop().ok_or_else(|| io::Error::other(format!("a damaged record: {text}"))))
            .collect()
    }

    /// Contacts that started at this time or later, oldest first.
    pub fn since(&self, time: Utc) -> io::Result<Vec<Qso>> {
        let read = || {
            let mut query = self.connection.prepare("SELECT adif FROM contacts WHERE date_time >= ? ORDER BY date_time, id")?;
            let rows = query.query_map([date_time(time)], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()
        };
        Ok(read().map_err(error)?.iter().flat_map(|text| read_adif(text.as_bytes())).map(|(q, _)| q).collect())
    }

    /// The stations worked on this band at this time or later.
    pub fn worked_since(&self, band: &str, time: Utc) -> io::Result<HashSet<String>> {
        let read = || {
            let mut query = self.connection.prepare("SELECT DISTINCT callsign FROM contacts WHERE date_time >= ? AND band = ?")?;
            let rows = query.query_map([date_time(time).as_str(), band], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<HashSet<String>>>()
        };
        read().map_err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qso(call: &str, band: &str, minutes: i64) -> Qso {
        Qso {
            call: call.into(),
            grid: "EN37".into(),
            mode: "FT4".into(),
            report_sent: "-11".into(),
            report_received: "+02".into(),
            start: Utc::from_unix_ms(1_798_675_200_000 + minutes * 60_000),
            end: Utc::from_unix_ms(1_798_675_200_000 + minutes * 60_000 + 45_000),
            freq_hz: 14_081_234,
            band: band.into(),
            my_call: "K1ABC".into(),
            my_grid: "FN42".into(),
            tx_power: String::new(),
            comment: "it's; a <b> \"c\"".into(),
            my_park: "US-1234".into(),
        }
    }

    #[test]
    fn keeps_and_finds_contacts() {
        let folder = std::env::temp_dir().join(format!("database-test-{}", std::process::id()));
        let (adi, file) = (Logbook::new(folder.join("log.adi")), folder.join("log.sqlite"));
        let (old, new) = (qso("N0AA", "20m", 0), qso("W9XYZ", "20m", 60));
        adi.add(&old).unwrap();
        // The contacts in the ADIF file are copied once.
        let (db, copied) = Database::open(&file, &adi).unwrap();
        assert_eq!(copied, Some(1));
        db.add(&new, Some(4821)).unwrap();
        db.add(&qso("G4ABC", "40m", 60), None).unwrap();
        drop(db);
        let (db, copied) = Database::open(&file, &adi).unwrap();
        assert_eq!(copied, None);

        assert_eq!(db.since(old.start).unwrap(), [old.clone(), new.clone(), qso("G4ABC", "40m", 60)]);
        assert_eq!(db.since(new.start).unwrap().len(), 2);
        assert_eq!(db.worked_since("20m", new.start).unwrap(), ["W9XYZ".to_string()].into());
        assert_eq!(db.worked_since("20m", old.start).unwrap().len(), 2);
        assert!(db.worked_since("20m", Utc::from_unix_ms(1_798_675_200_000 + 61 * 60_000)).unwrap().is_empty());

        assert_eq!(db.pota_session(4821).unwrap(), [(new.clone(), new.to_adif())]);
        assert!(db.pota_session(1).unwrap().is_empty());

        type Row = (String, String, String, f64, String, String, String);
        let row = |call: &str| -> Row {
            let sql = "SELECT date_time, callsign, band, frequency, mode, grid, adif FROM contacts WHERE callsign = ?";
            db.connection
                .query_row(sql, [call], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
                .unwrap()
        };
        let text = std::fs::read_to_string(folder.join("log.adi")).unwrap();
        let line = text.lines().last().unwrap();
        let expect = ("2026-12-31 00:00:00".into(), "N0AA".into(), "20m".into(), 14.081234, "FT4".into(), "EN37".into(), line.into());
        assert_eq!(row("N0AA"), expect, "copied from the file");
        assert_eq!(row("W9XYZ").6, new.to_adif());
        drop(db);

        // A database from version 1.1.0 gets the new field and keeps its contacts.
        let old_db = Connection::open(&file).unwrap();
        old_db.execute_batch("ALTER TABLE contacts DROP COLUMN pota_session; PRAGMA user_version = 1;").unwrap();
        drop(old_db);
        let (db, copied) = Database::open(&file, &adi).unwrap();
        assert!(copied.is_none() && db.since(old.start).unwrap().len() == 3);
        assert!(db.pota_session(4821).unwrap().is_empty());
        db.add(&new, Some(7)).unwrap();
        drop(db);
        let (db, _) = Database::open(&file, &adi).unwrap();
        assert_eq!(db.pota_session(7).unwrap().len(), 1);
        drop(db);

        // Something else with that name is left alone.
        std::fs::write(&file, "not a database, but long enough to look at").unwrap();
        assert!(Database::open(&file, &adi).is_err());
        assert!(std::fs::read_to_string(&file).unwrap().starts_with("not a database"));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
