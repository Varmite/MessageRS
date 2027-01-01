//! Local copy of chats and messages. The Signal session lives in a separate database.
use rusqlite::{Connection, OptionalExtension, Result, params};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// How messages that can be seen only once are described. Their content is never kept.
pub const VIEW_ONCE: [&str; 5] = ["View once photo", "View once video", "View once voice message", "View once audio", "View once message"];
/// Everyone's statuses are kept as the messages of this chat, which is never listed.
pub const STATUS: &str = "status@broadcast";
/// How long a status lasts, in seconds.
pub const STATUS_LIFE: i64 = 24 * 3600;
pub const WAITING: &str = "Waiting for this message. Open WhatsApp on your phone.";

pub const FAILED: i64 = -1;
pub const PENDING: i64 = 0;
pub const SENT: i64 = 1;
pub const DELIVERED: i64 = 2;
pub const READ: i64 = 3;
/// Only people can have this one: a message that was played counts as read.
pub const PLAYED: i64 = 4;
/// A missed call, listed among the messages but unknown to the server as one.
pub const CALL: i64 = 9;
/// Deleted for everyone. Only a note about that is left.
pub const DELETED: i64 = 10;
/// Deleted for this account. The empty row stays, so that a late copy cannot bring the message back.
const HIDDEN: i64 = 11;

#[derive(Clone, Default)]
pub struct Msg {
    pub id: String,
    pub sender: String,
    /// The sender as their own chat and photo are filed, which can differ from `sender`.
    pub person: String,
    pub sender_name: String,
    pub from_me: bool,
    pub ts: i64,
    pub text: String,
    pub status: i64,
    /// The encoded message, kept when it is more than plain text.
    pub media: Option<Vec<u8>>,
    pub reactions: Vec<Reaction>,
    pub edited: bool,
}

#[derive(Clone)]
pub struct Reaction {
    pub emoji: String,
    pub name: String,
    pub from_me: bool,
}

/// A pinned message, as far as the bar above a chat shows it.
#[derive(Clone, PartialEq, Debug)]
pub struct Pin {
    pub id: String,
    pub by: String,
    pub text: String,
}

/// What one person did with a message of this account. The times are 0 until it happened.
#[derive(Clone, PartialEq, Debug)]
pub struct Receipt {
    pub jid: String,
    pub name: String,
    pub delivered: i64,
    pub read: i64,
    pub played: i64,
}

/// Keeps the first time of everything a person did.
const FIRST_TIMES: &str = "ON CONFLICT(chat,id,person) DO UPDATE SET delivered=iif(delivered=0,excluded.delivered,delivered),
    read=iif(read=0,excluded.read,read), played=iif(played=0,excluded.played,played)";

/// Who asks to edit a message, or to delete it for everyone.
pub enum Revoker<'a> {
    Me,
    /// The author, which has to be checked.
    Person(&'a str),
    /// The server only lets admins send these.
    Admin,
}

pub struct Chat {
    pub jid: String,
    pub name: String,
    pub ts: i64,
    pub unread: i64,
    pub pinned: bool,
    pub preview: String,
    /// Delivery status of the newest message, when it is ours.
    pub status: Option<i64>,
}

pub struct Unread {
    pub wire: String,
    /// (sender, message id)
    pub ids: Vec<(String, String)>,
}

pub struct Store(Mutex<Connection>);

pub fn is_group(jid: &str) -> bool {
    jid.ends_with("@g.us")
}

/// Direct chats and groups only: status posts and channels have no place in the UI yet.
pub fn is_chat(jid: &str) -> bool {
    is_group(jid) || jid.ends_with("@s.whatsapp.net") || jid.ends_with("@lid")
}

pub fn fallback_name(jid: &str) -> String {
    match jid.split_once('@') {
        Some((user, "s.whatsapp.net")) => format!("+{user}"),
        Some((_, "g.us")) => "Group".into(),
        _ => "Unknown contact".into(),
    }
}

/// WhatsApp addresses one person by phone number or by an opaque "LID".
/// Chats are keyed by phone number as soon as the pairing of the two is known.
fn canonical(c: &Connection, jid: &str) -> Result<String> {
    Ok(c.query_row("SELECT pn FROM lids WHERE lid=?1", [jid], |r| r.get(0)).optional()?.unwrap_or_else(|| jid.to_owned()))
}

fn read_until(c: &Connection, chat: &str, ts: i64) -> Result<bool> {
    let chat = canonical(c, chat)?;
    c.execute(
        "UPDATE chats SET unread=min(unread,(SELECT count(*) FROM messages WHERE chat=?1 AND from_me=0 AND status<>11 AND ts>?2)) WHERE jid=?1 AND unread>0",
        params![chat, ts],
    )?;
    Ok(c.query_row("SELECT unread=0 FROM chats WHERE jid=?1", [&chat], |r| r.get(0)).optional()?.unwrap_or(false))
}

/// Writes that belong in one transaction.
pub struct Tx<'a>(rusqlite::Transaction<'a>);

impl Tx<'_> {
    pub fn link(&self, lid: &str, pn: &str) -> Result<()> {
        if !lid.ends_with("@lid") || !pn.ends_with("@s.whatsapp.net") {
            return Ok(());
        }
        let c = &self.0;
        let changed = c.execute("INSERT INTO lids VALUES (?1,?2) ON CONFLICT(lid) DO UPDATE SET pn=excluded.pn WHERE pn<>excluded.pn", [lid, pn])?;
        if changed == 0 {
            return Ok(());
        }
        c.execute("UPDATE OR IGNORE messages SET chat=?2 WHERE chat=?1", [lid, pn])?;
        c.execute("DELETE FROM messages WHERE chat=?1", [lid])?;
        c.execute("UPDATE OR REPLACE pins SET chat=?2 WHERE chat=?1", [lid, pn])?;
        c.execute("UPDATE OR REPLACE pinned SET jid=?2 WHERE jid=?1", [lid, pn])?;
        for column in ["chat", "sender"] {
            c.execute(&format!("UPDATE OR REPLACE reactions SET {column}=?2 WHERE {column}=?1"), [lid, pn])?;
        }
        c.execute(
            &format!(
                "INSERT INTO receipts SELECT iif(chat=?1,?2,chat),id,iif(person=?1,?2,person),delivered,read,played
                 FROM receipts WHERE chat=?1 OR person=?1 {FIRST_TIMES}"
            ),
            [lid, pn],
        )?;
        c.execute("DELETE FROM receipts WHERE chat=?1 OR person=?1", [lid])?;
        c.execute(
            "INSERT INTO chats SELECT ?2,wire,name,ts,unread FROM chats WHERE jid=?1
             ON CONFLICT(jid) DO UPDATE SET ts=max(ts,excluded.ts), unread=unread+excluded.unread, wire=excluded.wire",
            [lid, pn],
        )?;
        c.execute("DELETE FROM chats WHERE jid=?1", [lid])?;
        c.execute(
            "INSERT INTO names SELECT ?2,saved,push FROM names WHERE jid=?1
             ON CONFLICT(jid) DO UPDATE SET saved=coalesce(saved,excluded.saved), push=coalesce(push,excluded.push)",
            [lid, pn],
        )?;
        c.execute("DELETE FROM names WHERE jid=?1", [lid])?;
        Ok(())
    }

    pub fn read_until(&self, chat: &str, ts: i64) -> Result<bool> {
        read_until(&self.0, chat, ts)
    }

    pub fn touch_chat(&self, wire: &str, name: Option<&str>, ts: i64, unread: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO chats VALUES (?1,?2,?3,?4,?5) ON CONFLICT(jid) DO UPDATE SET
             wire=excluded.wire, name=coalesce(excluded.name,name), ts=max(ts,excluded.ts), unread=unread+excluded.unread",
            params![canonical(&self.0, wire)?, wire, name.filter(|n| !n.is_empty()), ts, unread],
        )?;
        Ok(())
    }

    /// Returns whether the message is new, so that a redelivery is not counted twice.
    pub fn add_message(&self, wire: &str, m: &Msg) -> Result<bool> {
        let n = self.0.execute(
            "INSERT INTO messages(chat,id,sender,from_me,ts,text,status,media) VALUES (?1,?2,?3,?4,?5,?6,?7,?9)
             ON CONFLICT(chat,id) DO UPDATE SET text=excluded.text, media=excluded.media WHERE text=?8 AND excluded.text<>?8",
            params![canonical(&self.0, wire)?, m.id, m.sender, m.from_me, m.ts, m.text, m.status, WAITING, m.media],
        )?;
        if m.from_me {
            // After a reconnect, receipts can come before the message that was sent on the phone.
            self.settle(&canonical(&self.0, wire)?, &m.id)?;
        }
        Ok(n > 0)
    }

    /// Brings the ticks of an own message in line with what is known about the people it went to.
    fn settle(&self, chat: &str, id: &str) -> Result<()> {
        let c = &self.0;
        // The row without a person says that everyone else has one.
        let (all, people, got, read): (bool, i64, i64, i64) = c.query_row(
            "SELECT count(*)>count(nullif(person,'')), count(nullif(person,'')), coalesce(sum(delivered+read+played>0),0), coalesce(sum(read+played>0),0)
             FROM receipts WHERE chat=?1 AND id=?2",
            [chat, id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        if is_group(chat) && all && people > 0 {
            let status = if read == people {
                READ
            } else if got == people {
                DELIVERED
            } else {
                SENT
            };
            c.execute("UPDATE messages SET status=?3 WHERE chat=?1 AND id=?2 AND from_me=1 AND status BETWEEN 1 AND 3", params![chat, id, status])?;
        } else if got > 0 {
            // Without knowing everyone in a group, nobody can say that all have read it.
            let status = if read > 0 && !is_group(chat) { READ } else { DELIVERED };
            c.execute("UPDATE messages SET status=?3 WHERE chat=?1 AND id=?2 AND from_me=1 AND status<?3", params![chat, id, status])?;
            if status == READ && chat != STATUS {
                // Whoever reads a message in a chat has seen those above it.
                c.execute(
                    "UPDATE messages SET status=3 WHERE chat=?1 AND from_me=1 AND status IN (1,2) AND ts<=(SELECT ts FROM messages WHERE chat=?1 AND id=?2)",
                    [chat, id],
                )?;
            }
        }
        Ok(())
    }

    /// Received messages carry the server's time. With a clock that is behind, an answer would land above what it answers.
    pub fn time_to_send(&self, chat: &str, now: i64) -> Result<i64> {
        self.0.query_row("SELECT max(?2,coalesce(max(ts),0)) FROM messages WHERE chat=?1", params![canonical(&self.0, chat)?, now], |r| r.get(0))
    }

    /// What the phone says about a pinned chat while it hands over its history. Later changes are known better already.
    pub fn was_pinned(&self, wire: &str, at: i64) -> Result<()> {
        self.0.execute("INSERT OR IGNORE INTO pinned VALUES (?1,?2,?3)", params![canonical(&self.0, wire)?, wire, at])?;
        Ok(())
    }

    /// Pins a message until this time, or takes the pin back when that is over. The latest change `at` counts.
    pub fn pin(&self, chat: &str, id: &str, at: i64, until: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO pins VALUES (?1,?2,?3,?4) ON CONFLICT(chat,id) DO UPDATE SET at=excluded.at, until=excluded.until WHERE excluded.at>=at",
            params![canonical(&self.0, chat)?, id, at, until],
        )?;
        Ok(())
    }

    /// `sender` is empty for this account. An empty emoji takes the reaction back.
    pub fn react(&self, chat: &str, id: &str, sender: &str, emoji: &str, ts: i64) -> Result<()> {
        self.0.execute(
            "INSERT INTO reactions VALUES (?1,?2,?3,?4,?5) ON CONFLICT(chat,id,sender) DO UPDATE SET
             emoji=excluded.emoji, ts=excluded.ts WHERE excluded.ts>=ts",
            params![canonical(&self.0, chat)?, id, canonical(&self.0, sender)?, emoji, ts],
        )?;
        Ok(())
    }

    /// Gives a message the text and content that `new` makes of the old ones, if `by` wrote it and no later edit is known.
    pub fn edit(&self, chat: &str, id: &str, by: Revoker, at: i64, new: impl FnOnce(&Msg) -> Option<(String, Option<Vec<u8>>)>) -> Result<()> {
        let c = &self.0;
        let chat = canonical(c, chat)?;
        let old = c
            .query_row("SELECT from_me,sender,text,media,status FROM messages WHERE chat=?1 AND id=?2 AND status<9 AND edited<?3", params![chat, id, at], |r| {
                Ok(Msg { from_me: r.get(0)?, sender: r.get(1)?, text: r.get(2)?, media: r.get(3)?, status: r.get(4)?, ..Default::default() })
            })
            .optional()?;
        let Some(old) = old else { return Ok(()) };
        let allowed = match by {
            Revoker::Me => old.from_me,
            Revoker::Person(who) => !old.from_me && (!is_group(&chat) && chat != STATUS || canonical(c, who)? == canonical(c, &old.sender)?),
            Revoker::Admin => false,
        };
        if let Some((text, media)) = new(&old).filter(|_| allowed) {
            c.execute("UPDATE messages SET text=?3, media=?4, edited=?5 WHERE chat=?1 AND id=?2", params![chat, id, text, media, at])?;
        }
        Ok(())
    }

    /// Deletes a message for everyone, if `by` has the right to.
    pub fn revoke(&self, chat: &str, id: &str, by: Revoker) -> Result<()> {
        let c = &self.0;
        let chat = canonical(c, chat)?;
        let author: Option<(bool, String)> =
            c.query_row("SELECT from_me,sender FROM messages WHERE chat=?1 AND id=?2 AND status<9", [&chat, id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((from_me, sender)) = author else { return Ok(()) };
        let (allowed, note) = match by {
            Revoker::Me => (from_me, "You deleted this message"),
            Revoker::Person(who) => {
                (!from_me && (!is_group(&chat) && chat != STATUS || canonical(c, who)? == canonical(c, &sender)?), "This message was deleted")
            }
            Revoker::Admin => (is_group(&chat), "An admin deleted this message"),
        };
        if allowed {
            c.execute("UPDATE messages SET text=?3, status=?4, media=NULL, edited=0 WHERE chat=?1 AND id=?2", params![chat, id, note, DELETED])?;
            c.execute("DELETE FROM reactions WHERE chat=?1 AND id=?2", [&chat, id])?;
            c.execute("DELETE FROM receipts WHERE chat=?1 AND id=?2", [&chat, id])?;
        }
        Ok(())
    }

    /// Deletes a message for this account only.
    pub fn hide(&self, chat: &str, id: &str) -> Result<()> {
        let chat = canonical(&self.0, chat)?;
        self.0.execute(
            "INSERT INTO messages(chat,id,sender,from_me,ts,text,status) VALUES (?1,?2,'',0,0,'',?3)
             ON CONFLICT(chat,id) DO UPDATE SET text='', media=NULL, status=excluded.status",
            params![chat, id, HIDDEN],
        )?;
        self.0.execute("DELETE FROM reactions WHERE chat=?1 AND id=?2", [&chat, id])?;
        self.0.execute("DELETE FROM receipts WHERE chat=?1 AND id=?2", [&chat, id])?;
        Ok(())
    }

    pub fn push_name(&self, jid: &str, name: &str) -> Result<()> {
        if !name.is_empty() {
            self.0.execute(
                "INSERT INTO names VALUES (?1,NULL,?2) ON CONFLICT(jid) DO UPDATE SET push=excluded.push",
                [canonical(&self.0, jid)?.as_str(), name],
            )?;
        }
        Ok(())
    }

    pub fn saved_name(&self, jid: &str, name: &str) -> Result<()> {
        if !name.is_empty() {
            self.0.execute(
                "INSERT INTO names VALUES (?1,?2,NULL) ON CONFLICT(jid) DO UPDATE SET saved=excluded.saved",
                [canonical(&self.0, jid)?.as_str(), name],
            )?;
        }
        Ok(())
    }

    /// Group subjects refresh known chats and list groups that have no messages here yet.
    pub fn group_name(&self, jid: &str, name: &str) -> Result<()> {
        self.touch_chat(jid, Some(name), 0, 0)
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let c = Connection::open(path)?;
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS chats(jid TEXT PRIMARY KEY, wire TEXT NOT NULL, name TEXT, ts INTEGER NOT NULL, unread INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS messages(chat TEXT NOT NULL, id TEXT NOT NULL, sender TEXT NOT NULL, from_me INTEGER NOT NULL,
                 ts INTEGER NOT NULL, text TEXT NOT NULL, status INTEGER NOT NULL, PRIMARY KEY(chat,id));
             CREATE INDEX IF NOT EXISTS messages_by_time ON messages(chat,ts);
             CREATE TABLE IF NOT EXISTS names(jid TEXT PRIMARY KEY, saved TEXT, push TEXT);
             CREATE TABLE IF NOT EXISTS lids(lid TEXT PRIMARY KEY, pn TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS account(jid TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS reactions(chat TEXT NOT NULL, id TEXT NOT NULL, sender TEXT NOT NULL, emoji TEXT NOT NULL,
                 ts INTEGER NOT NULL, PRIMARY KEY(chat,id,sender));
             CREATE TABLE IF NOT EXISTS receipts(chat TEXT NOT NULL, id TEXT NOT NULL, person TEXT NOT NULL, delivered INTEGER NOT NULL,
                 read INTEGER NOT NULL, played INTEGER NOT NULL, PRIMARY KEY(chat,id,person)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS pins(chat TEXT NOT NULL, id TEXT NOT NULL, at INTEGER NOT NULL, until INTEGER NOT NULL, PRIMARY KEY(chat,id));
             CREATE TABLE IF NOT EXISTS pinned(jid TEXT PRIMARY KEY, wire TEXT NOT NULL, at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS mutes(jid TEXT PRIMARY KEY, until INTEGER NOT NULL);",
        )?;
        // Databases made before media support lack this column.
        if c.prepare("SELECT media FROM messages").is_err() {
            c.execute_batch("ALTER TABLE messages ADD COLUMN media BLOB")?;
        }
        // Databases made before 1.1.8 lack this one. It holds the time of the last edit in milliseconds.
        if c.prepare("SELECT edited FROM messages").is_err() {
            c.execute_batch("ALTER TABLE messages ADD COLUMN edited INTEGER NOT NULL DEFAULT 0")?;
        }
        // Versions before 1.1.10 lost receipts. Whoever read a later message in a chat has seen those above it.
        c.execute_batch(
            "UPDATE messages AS m SET status=3 WHERE from_me=1 AND status IN (1,2) AND (chat LIKE '%@s.whatsapp.net' OR chat LIKE '%@lid')
             AND ts<=(SELECT max(ts) FROM messages n WHERE n.chat=m.chat AND n.from_me=1 AND n.status=3)",
        )?;
        Ok(Self(Mutex::new(c)))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn write<T>(&self, f: impl FnOnce(&Tx) -> Result<T>) -> Result<T> {
        let mut db = self.db();
        let tx = Tx(db.transaction()?);
        let out = f(&tx)?;
        tx.0.commit()?;
        Ok(out)
    }

    /// Another account's chats must never show up under this one. Returns whether they were erased.
    pub fn use_account(&self, jid: &str) -> Result<bool> {
        self.write(|tx| {
            let old: Option<String> = tx.0.query_row("SELECT jid FROM account", [], |r| r.get(0)).optional()?;
            let switched = old.as_deref() != Some(jid);
            if switched {
                tx.0.execute_batch(
                    "DELETE FROM chats; DELETE FROM messages; DELETE FROM names; DELETE FROM lids; DELETE FROM reactions; DELETE FROM receipts; DELETE FROM pins; DELETE FROM pinned; DELETE FROM mutes; DELETE FROM account;",
                )?;
                tx.0.execute("INSERT INTO account VALUES (?1)", [jid])?;
            }
            Ok(switched)
        })
    }

    /// The statuses that can still be watched, oldest first. Those with the status `READ` were watched, or by someone else when they are own.
    pub fn statuses(&self, now: i64) -> Result<Vec<Msg>> {
        const MOST: usize = 2000;
        let mut all = self.messages(STATUS, MOST, "")?;
        all.retain(|m| m.ts > now - STATUS_LIFE && m.status < CALL && m.text != WAITING);
        Ok(all)
    }

    /// Notes that statuses of others were watched.
    pub fn watched(&self, ids: &[String]) -> Result<()> {
        let db = self.db();
        ids.iter().try_for_each(|id| {
            db.execute("UPDATE messages SET status=?3 WHERE chat=?1 AND id=?2 AND from_me=0 AND status<?3", params![STATUS, id, READ]).map(drop)
        })
    }

    /// Forgets the statuses whose time is over, and returns them.
    pub fn end_statuses(&self, now: i64) -> Result<Vec<Msg>> {
        let mut old = self.messages(STATUS, usize::MAX >> 1, "")?;
        old.retain(|m| m.ts <= now - STATUS_LIFE);
        let db = self.db();
        for table in ["messages", "reactions", "receipts"] {
            let mut delete = db.prepare(&format!("DELETE FROM {table} WHERE chat=?1 AND id=?2"))?;
            old.iter().try_for_each(|m| delete.execute([STATUS, &m.id]).map(drop))?;
        }
        Ok(old)
    }

    /// The people saved as contacts.
    pub fn contacts(&self) -> Result<Vec<String>> {
        self.db().prepare("SELECT jid FROM names WHERE saved IS NOT NULL AND jid LIKE '%@s.whatsapp.net'")?.query_map([], |r| r.get(0))?.collect()
    }

    pub fn canonical(&self, jid: &str) -> Result<String> {
        canonical(&self.db(), jid)
    }

    /// Messages to people that were sent on the phone since `after` and could not be read here: chat as the server calls it, sender, id and time.
    pub fn waiting(&self, after: i64) -> Result<Vec<(String, String, String, i64)>> {
        self.db()
            .prepare(
                "SELECT coalesce(c.wire,m.chat),m.sender,m.id,m.ts FROM messages m LEFT JOIN chats c ON c.jid=m.chat
                 WHERE m.text=?1 AND m.from_me=1 AND m.sender<>'' AND m.ts>?2 AND m.chat NOT LIKE '%@g.us' AND m.chat<>?3 ORDER BY m.ts DESC",
            )?
            .query_map(params![WAITING, after, STATUS], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect()
    }

    /// Whether the newest message that the phone sent to a person could not be read, so that the session with the phone is broken.
    pub fn phone_unreadable(&self) -> Result<bool> {
        let newest = self.db().query_row(
            "SELECT text=?1 FROM messages WHERE from_me=1 AND sender<>'' AND chat NOT LIKE '%@g.us' AND chat<>?2 AND status<9 ORDER BY ts DESC LIMIT 1",
            [WAITING, STATUS],
            |r| r.get(0),
        );
        Ok(newest.optional()?.unwrap_or(false))
    }

    /// Messages still pending when the app last closed never got an answer from the server.
    pub fn fail_pending(&self) -> Result<()> {
        self.db().execute("UPDATE messages SET status=?1 WHERE from_me=1 AND status=?2", [FAILED, PENDING])?;
        Ok(())
    }

    pub fn set_status(&self, chat: &str, id: &str, status: i64) -> Result<()> {
        self.db().execute(
            "UPDATE messages SET status=?3 WHERE chat=?1 AND id=?2 AND from_me=1 AND status<?4",
            // A late failure or retry must not hide a delivery receipt.
            params![chat, id, status, if status == PENDING { SENT } else { status.max(SENT) }],
        )?;
        Ok(())
    }

    /// The address the server uses for a chat, which can differ from its key here.
    pub fn wire(&self, chat: &str) -> Result<String> {
        Ok(self.db().query_row("SELECT wire FROM chats WHERE jid=?1", [chat], |r| r.get(0)).optional()?.unwrap_or_else(|| chat.to_owned()))
    }

    /// Whether the people in this group go by LID, judging by the newest message of someone else.
    pub fn uses_lids(&self, chat: &str) -> Result<bool> {
        let sender = self
            .db()
            .query_row("SELECT sender FROM messages WHERE chat=?1 AND from_me=0 AND sender<>'' ORDER BY ts DESC LIMIT 1", [chat], |r| r.get::<_, String>(0));
        Ok(sender.optional()?.is_some_and(|s| s.ends_with("@lid")))
    }

    /// Whether this side wrote a message. `None` when it is not here.
    pub fn is_own(&self, chat: &str, id: &str) -> Result<Option<bool>> {
        self.db().query_row("SELECT from_me FROM messages WHERE chat=?1 AND id=?2", [chat, id], |r| r.get(0)).optional()
    }

    /// How many messages back one is, counting itself.
    pub fn depth(&self, chat: &str, id: &str) -> Result<Option<usize>> {
        let back: i64 = self.db().query_row(
            "SELECT count(*) FROM messages WHERE chat=?1 AND status<>11 AND ts>=(SELECT ts FROM messages WHERE chat=?1 AND id=?2 AND status<>11)",
            [chat, id],
            |r| r.get(0),
        )?;
        Ok((back > 0).then_some(back as usize))
    }

    /// Whether any message still carries this file, given its hash.
    pub fn uses_file(&self, hash: &[u8]) -> Result<bool> {
        self.db().query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE media IS NOT NULL AND instr(media,?1)>0)", [hash], |r| r.get(0))
    }

    pub fn set_media(&self, chat: &str, id: &str, media: &[u8]) -> Result<()> {
        self.db().execute("UPDATE messages SET media=?3 WHERE chat=?1 AND id=?2", params![chat, id, media])?;
        Ok(())
    }

    /// What is pinned in a chat at the time `now`, newest first. Every pin after the third takes the place of the oldest.
    pub fn pins(&self, chat: &str, now: i64) -> Result<Vec<Pin>> {
        self.db()
            .prepare(
                "SELECT m.id, m.from_me, coalesce(n.saved,n.push), coalesce(l.pn,m.sender), m.text
                 FROM pins p JOIN messages m ON m.chat=p.chat AND m.id=p.id LEFT JOIN lids l ON l.lid=m.sender LEFT JOIN names n ON n.jid=coalesce(l.pn,m.sender)
                 WHERE p.chat=?1 AND p.until>?2 AND m.status<9 ORDER BY p.at DESC, p.rowid DESC LIMIT 3",
            )?
            .query_map(params![chat, now], |r| {
                let (own, name, sender): (bool, Option<String>, String) = (r.get(1)?, r.get(2)?, r.get(3)?);
                Ok(Pin { id: r.get(0)?, by: if own { "You".into() } else { name.unwrap_or_else(|| fallback_name(&sender)) }, text: r.get(4)? })
            })?
            .collect()
    }

    /// Notes that `person` got, read or played these messages at the time `at`.
    pub fn receipt(&self, chat: &str, person: &str, ids: &[String], status: i64, at: i64) -> Result<()> {
        let chat = canonical(&self.db(), chat)?;
        let when = |what| if status == what { at } else { 0 };
        self.write(|tx| {
            let person = canonical(&tx.0, person)?;
            let mut add = tx.0.prepare(&format!("INSERT INTO receipts VALUES (?1,?2,?3,?4,?5,?6) {FIRST_TIMES}"))?;
            ids.iter().try_for_each(|id| {
                add.execute(params![chat, id, person, when(DELIVERED), when(READ), when(PLAYED)])?;
                tx.settle(&chat, id)
            })
        })
    }

    /// Notes everyone a message went to. Receipts of some may be here already.
    pub fn sent_to(&self, chat: &str, id: &str, people: &[String]) -> Result<()> {
        self.write(|tx| {
            let chat = canonical(&tx.0, chat)?;
            let mut add = tx.0.prepare("INSERT OR IGNORE INTO receipts VALUES (?1,?2,?3,0,0,0)")?;
            people.iter().try_for_each(|person| add.execute(params![chat, id, canonical(&tx.0, person)?]).map(drop))?;
            add.execute(params![chat, id, ""])?;
            tx.settle(&chat, id)
        })
    }

    /// Everyone a message went to, as far as known. Whoever did something last comes first.
    pub fn receipts(&self, chat: &str, id: &str) -> Result<Vec<Receipt>> {
        self.db()
            .prepare(
                "SELECT r.person,coalesce(n.saved,n.push),r.delivered,r.read,r.played FROM receipts r LEFT JOIN names n ON n.jid=r.person
                 WHERE r.chat=?1 AND r.id=?2 AND r.person<>'' ORDER BY max(r.delivered,r.read,r.played) DESC, lower(coalesce(n.saved,n.push,r.person))",
            )?
            .query_map([chat, id], |r| {
                let jid: String = r.get(0)?;
                let name = r.get::<_, Option<String>>(1)?.unwrap_or_else(|| fallback_name(&jid));
                Ok(Receipt { name, jid, delivered: r.get(2)?, read: r.get(3)?, played: r.get(4)? })
            })?
            .collect()
    }

    /// Another device read this chat up to `ts`. What came later stays unread. Returns whether nothing is unread now.
    pub fn read_until(&self, chat: &str, ts: i64) -> Result<bool> {
        read_until(&self.db(), chat, ts)
    }

    /// Another device read these messages, and with them everything before.
    pub fn read_elsewhere(&self, chat: &str, ids: &[String], or_else: i64) -> Result<bool> {
        let db = self.db();
        let chat = canonical(&db, chat)?;
        let mut last = None;
        for id in ids {
            last = last.max(db.query_row("SELECT ts FROM messages WHERE chat=?1 AND id=?2", [&chat, id], |r| r.get(0)).optional()?);
        }
        read_until(&db, &chat, last.unwrap_or(or_else))
    }

    pub fn take_unread(&self, chat: &str) -> Result<Option<Unread>> {
        let db = self.db();
        let row: Option<(String, i64)> =
            db.query_row("SELECT wire,unread FROM chats WHERE jid=?1 AND unread>0", [chat], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((wire, unread)) = row else { return Ok(None) };
        let ids = db
            .prepare("SELECT sender,id FROM messages WHERE chat=?1 AND from_me=0 AND status NOT IN (9,11) ORDER BY ts DESC, rowid DESC LIMIT ?2")?
            .query_map(params![chat, unread], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_>>()?;
        db.execute("UPDATE chats SET unread=0 WHERE jid=?1", [chat])?;
        Ok(Some(Unread { wire, ids }))
    }

    /// Makes messages unread again whose receipts could not be sent.
    pub fn untake(&self, chat: &str, count: usize) -> Result<()> {
        let db = self.db();
        db.execute("UPDATE chats SET unread=unread+?2 WHERE jid=?1", params![canonical(&db, chat)?, count as i64])?;
        Ok(())
    }

    /// How a person is called: as saved, else as they call themselves, else by number.
    pub fn name(&self, jid: &str) -> Result<String> {
        let db = self.db();
        let jid = canonical(&db, jid)?;
        let name: Option<Option<String>> = db.query_row("SELECT coalesce(saved,push) FROM names WHERE jid=?1", [&jid], |r| r.get(0)).optional()?;
        Ok(name.flatten().unwrap_or_else(|| fallback_name(&jid)))
    }

    /// What a chat is called: like [`Self::name`], or the group's subject.
    pub fn title(&self, jid: &str) -> Result<String> {
        let name: Option<Option<String>> = {
            let db = self.db();
            let sql = "SELECT coalesce(n.saved,c.name,n.push) FROM (SELECT ?1 jid) j LEFT JOIN chats c USING(jid) LEFT JOIN names n USING(jid)";
            db.query_row(sql, [jid], |r| r.get(0)).optional()?
        };
        Ok(name.flatten().unwrap_or_else(|| fallback_name(jid)))
    }

    /// Pins a chat since this time in milliseconds, or unpins it with 0. `wire` is how the account's devices call the chat.
    pub fn pin_chat(&self, wire: &str, at: i64) -> Result<()> {
        let db = self.db();
        db.execute(
            "INSERT INTO pinned VALUES (?1,?2,?3) ON CONFLICT(jid) DO UPDATE SET wire=excluded.wire, at=excluded.at",
            params![canonical(&db, wire)?, wire, at],
        )?;
        Ok(())
    }

    /// The address a chat was pinned under, and since when. It can only be unpinned under the same one.
    pub fn pinned(&self, chat: &str) -> Result<Option<(String, i64)>> {
        self.db().query_row("SELECT wire,at FROM pinned WHERE jid=?1 AND at>0", [chat], |r| Ok((r.get(0)?, r.get(1)?))).optional()
    }

    pub fn count_pinned(&self) -> Result<i64> {
        self.db().query_row("SELECT count(*) FROM pinned JOIN chats USING(jid) WHERE at>0", [], |r| r.get(0))
    }

    /// Whether the chats that were pinned before this app listened for that are here.
    pub fn knows_pinned(&self) -> Result<bool> {
        self.db().query_row("PRAGMA user_version", [], |r| Ok(r.get::<_, i64>(0)? >= 1))
    }

    pub fn now_knows_pinned(&self) -> Result<()> {
        self.db().execute_batch("PRAGMA user_version=1")
    }

    /// Mutes a chat until this time in milliseconds.
    pub fn mute(&self, jid: &str, until: i64) -> Result<()> {
        let db = self.db();
        db.execute("INSERT INTO mutes VALUES (?1,?2) ON CONFLICT(jid) DO UPDATE SET until=excluded.until", params![canonical(&db, jid)?, until])?;
        Ok(())
    }

    pub fn unread(&self, chat: &str) -> Result<i64> {
        let db = self.db();
        Ok(db.query_row("SELECT unread FROM chats WHERE jid=?1", [canonical(&db, chat)?], |r| r.get(0)).optional()?.unwrap_or(0))
    }

    /// Unread messages in all chats that are not muted.
    pub fn all_unread(&self) -> Result<i64> {
        self.db().query_row(
            "SELECT coalesce(sum(unread),0) FROM chats WHERE jid NOT IN (SELECT coalesce(l.pn,m.jid) FROM mutes m LEFT JOIN lids l ON l.lid=m.jid WHERE m.until>?1)",
            [jiff::Timestamp::now().as_millisecond()],
            |r| r.get(0),
        )
    }

    pub fn muted(&self, jid: &str) -> Result<bool> {
        let db = self.db();
        // The mute can be older than the pairing of a person's two ids.
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM mutes WHERE until>?2 AND jid=coalesce((SELECT jid FROM mutes WHERE jid=?1),(SELECT lid FROM lids WHERE pn=?1)))",
            params![canonical(&db, jid)?, jiff::Timestamp::now().as_millisecond()],
            |r| r.get(0),
        )
    }

    /// Existing chats, newest first, then saved contacts without a chat when searching.
    pub fn chats(&self, search: &str) -> Result<Vec<Chat>> {
        let db = self.db();
        let mut chats: Vec<Chat> = db
            .prepare(
                "SELECT c.jid, coalesce(n.saved,c.name,n.push), c.ts, c.unread, coalesce(substr(m.text,1,120),''),
                   iif(m.from_me AND m.status<9,m.status,NULL), iif(m.from_me,NULL,coalesce(s.saved,s.push)), coalesce(p.at,0)
                 FROM chats c LEFT JOIN pinned p ON p.jid=c.jid LEFT JOIN names n ON n.jid=c.jid
                 LEFT JOIN messages m ON m.rowid=(SELECT rowid FROM messages WHERE chat=c.jid AND status<>11 ORDER BY ts DESC, rowid DESC LIMIT 1)
                 LEFT JOIN lids l ON l.lid=m.sender LEFT JOIN names s ON s.jid=coalesce(l.pn,m.sender)
                 UNION ALL
                 SELECT n.jid, n.saved, 0, 0, '', NULL, NULL, 0 FROM names n
                 WHERE ?1<>'' AND n.saved IS NOT NULL AND n.jid NOT IN (SELECT jid FROM chats)
                 ORDER BY 8 DESC, 3 DESC, 2",
            )?
            .query_map([search], |r| {
                let jid: String = r.get(0)?;
                let text: String = r.get(4)?;
                let sender: Option<String> = r.get(6)?;
                Ok(Chat {
                    name: r.get::<_, Option<String>>(1)?.unwrap_or_else(|| fallback_name(&jid)),
                    ts: r.get(2)?,
                    unread: r.get(3)?,
                    pinned: r.get::<_, i64>(7)? > 0,
                    preview: match sender {
                        Some(sender) if is_group(&jid) => format!("{sender}: {text}"),
                        _ => text,
                    },
                    status: r.get(5)?,
                    jid,
                })
            })?
            .collect::<Result<_>>()?;
        let needle = search.to_lowercase();
        chats.retain(|c| c.name.to_lowercase().contains(&needle) || c.jid.starts_with(needle.trim_start_matches('+')));
        Ok(chats)
    }

    /// The newest `limit` messages containing `find`, oldest first.
    pub fn messages(&self, chat: &str, limit: usize, find: &str) -> Result<Vec<Msg>> {
        let db = self.db();
        let mut msgs: Vec<Msg> = db
            .prepare(
                "SELECT m.id, m.sender, coalesce(n.saved,n.push), m.from_me, m.ts, m.text, m.status, coalesce(l.pn,m.sender), m.media, m.edited>0
                 FROM messages m LEFT JOIN lids l ON l.lid=m.sender LEFT JOIN names n ON n.jid=coalesce(l.pn,m.sender)
                 WHERE m.chat=?1 AND m.status<>11 AND (?3='' OR instr(lower(m.text),lower(?3))>0) ORDER BY m.ts DESC, m.rowid DESC LIMIT ?2",
            )?
            .query_map(params![chat, limit as i64, find], |r| {
                let who: String = r.get(7)?;
                Ok(Msg {
                    id: r.get(0)?,
                    sender: r.get(1)?,
                    sender_name: r.get::<_, Option<String>>(2)?.unwrap_or_else(|| fallback_name(&who)),
                    person: who,
                    from_me: r.get(3)?,
                    ts: r.get(4)?,
                    text: r.get(5)?,
                    status: r.get(6)?,
                    media: r.get(8)?,
                    reactions: vec![],
                    edited: r.get(9)?,
                })
            })?
            .collect::<Result<_>>()?;
        msgs.reverse();
        let Some(oldest) = msgs.first().map(|m| m.ts) else { return Ok(msgs) };
        let mut reactions: HashMap<String, Vec<Reaction>> = HashMap::new();
        let mut query = db.prepare(
            "SELECT r.id, r.emoji, r.sender, coalesce(n.saved,n.push) FROM messages m JOIN reactions r ON r.chat=m.chat AND r.id=m.id
             LEFT JOIN names n ON n.jid=r.sender WHERE m.chat=?1 AND m.ts>=?2 AND r.emoji<>'' ORDER BY r.ts",
        )?;
        let mut rows = query.query(params![chat, oldest])?;
        while let Some(r) = rows.next()? {
            let sender: String = r.get(2)?;
            let from_me = sender.is_empty();
            let name = if from_me { "You".into() } else { r.get::<_, Option<String>>(3)?.unwrap_or_else(|| fallback_name(&sender)) };
            reactions.entry(r.get(0)?).or_default().push(Reaction { emoji: r.get(1)?, name, from_me });
        }
        for m in &mut msgs {
            m.reactions = reactions.remove(&m.id).unwrap_or_default();
        }
        Ok(msgs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LID: &str = "999@lid";
    const PN: &str = "15550001111@s.whatsapp.net";

    fn msg(id: &str, from_me: bool, ts: i64, text: &str) -> Msg {
        Msg { id: id.into(), sender: LID.into(), sender_name: String::new(), from_me, ts, text: text.into(), status: PENDING, ..Default::default() }
    }

    fn store() -> Store {
        Store::open(Path::new(":memory:")).unwrap()
    }

    #[test]
    fn a_senders_photo_is_found_by_phone_number() {
        let s = store();
        s.write(|tx| tx.add_message("1@g.us", &msg("a", false, 1, "hi"))).unwrap();
        assert_eq!(s.messages("1@g.us", 9, "").unwrap()[0].person, LID);
        s.write(|tx| tx.link(LID, PN)).unwrap();
        assert_eq!(s.messages("1@g.us", 9, "").unwrap()[0].person, PN);
    }

    #[test]
    fn mutes_end_and_follow_a_person() {
        let s = store();
        assert!(!s.muted(LID).unwrap());
        s.mute(LID, i64::MAX).unwrap();
        s.write(|tx| tx.link(LID, PN)).unwrap();
        assert!(s.muted(LID).unwrap() && s.muted(PN).unwrap());
        s.mute(PN, 0).unwrap();
        assert!(!s.muted(LID).unwrap() && !s.muted(PN).unwrap());
        s.mute("1@g.us", 1).unwrap();
        assert!(!s.muted("1@g.us").unwrap(), "it ended in 1970");
    }

    #[test]
    fn titles_prefer_the_saved_name() {
        let s = store();
        assert_eq!(s.title(PN).unwrap(), "+15550001111");
        s.write(|tx| tx.group_name("1@g.us", "Hike").and(tx.push_name(PN, "ana")).and(tx.touch_chat("1@g.us", Some("Hike"), 1, 0))).unwrap();
        assert_eq!((s.title("1@g.us").unwrap(), s.title(PN).unwrap()), ("Hike".into(), "ana".into()));
        s.write(|tx| tx.saved_name(PN, "Ana")).unwrap();
        assert_eq!(s.title(PN).unwrap(), "Ana");
    }

    #[test]
    fn lid_and_phone_chats_merge() {
        let s = store();
        s.write(|tx| {
            for (chat, id, ts) in [(LID, "a", 1), (PN, "b", 2), (LID, "b", 2)] {
                tx.add_message(chat, &msg(id, false, ts, id))?;
                tx.touch_chat(chat, None, ts, 1)?;
            }
            tx.push_name(LID, "Ana")?;
            tx.link(LID, PN)?;
            // Anything still addressed to the LID now lands in the merged chat.
            tx.add_message(LID, &msg("c", false, 3, "c"))
        })
        .unwrap();
        let chats = s.chats("").unwrap();
        assert_eq!((chats.len(), chats[0].jid.as_str(), chats[0].name.as_str()), (1, PN, "Ana"));
        let msgs = s.messages(PN, 10, "").unwrap();
        assert_eq!(msgs.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(msgs[0].sender_name, "Ana");
    }

    #[test]
    fn redelivery_is_ignored_but_fills_a_placeholder() {
        let s = store();
        let add = |id, text| s.write(|tx| tx.add_message(PN, &msg(id, false, 1, text))).unwrap();
        assert!(add("x", "hello"));
        assert!(!add("x", "overwritten"));
        assert!(add("y", WAITING));
        assert!(!add("y", WAITING));
        assert!(add("y", "recovered"));
        let texts: Vec<_> = s.messages(PN, 10, "").unwrap().into_iter().map(|m| m.text).collect();
        assert_eq!(texts, ["hello", "recovered"]);
    }

    #[test]
    fn status_only_moves_forward_except_retry() {
        let s = store();
        s.write(|tx| tx.add_message(PN, &msg("m", true, 1, "hi"))).unwrap();
        let status = || s.messages(PN, 1, "").unwrap()[0].status;
        for (set, want) in [(FAILED, FAILED), (PENDING, PENDING), (READ, READ), (SENT, READ), (DELIVERED, READ), (FAILED, READ), (PENDING, READ)] {
            s.set_status(PN, "m", set).unwrap();
            assert_eq!(status(), want, "after setting {set}");
        }
    }

    #[test]
    fn receipts_are_kept_per_person_and_follow_a_merge() {
        let (s, group, ids) = (store(), "1@g.us", ["m".to_string()]);
        s.write(|tx| tx.add_message(group, &msg("m", true, 1, "hi"))).unwrap();
        s.sent_to(group, "m", &[LID.into(), "2@s.whatsapp.net".into()]).unwrap();
        s.receipt(group, LID, &ids, DELIVERED, 5).unwrap();
        s.receipt(group, PN, &ids, READ, 6).unwrap();
        s.write(|tx| tx.link(LID, PN)).unwrap();
        s.receipt(group, LID, &ids, READ, 9).unwrap();
        s.receipt(group, LID, &ids, PLAYED, 9).unwrap();
        let seen = || -> Vec<_> { s.receipts(group, "m").unwrap().into_iter().map(|r| (r.jid, r.delivered, r.read, r.played)).collect() };
        assert_eq!(seen(), [(PN.into(), 5, 6, 9), ("2@s.whatsapp.net".into(), 0, 0, 0)]);
        s.write(|tx| tx.revoke(group, "m", Revoker::Me)).unwrap();
        assert_eq!(seen(), []);
    }

    #[test]
    fn only_own_messages_from_the_phone_are_asked_for_again() {
        let s = store();
        s.write(|tx| {
            tx.touch_chat(LID, None, 1, 0)?;
            tx.link(LID, PN)?;
            tx.add_message(PN, &msg("old", true, 1, WAITING))?;
            tx.add_message(PN, &msg("lost", true, 5, WAITING))?;
            tx.add_message(PN, &msg("theirs", false, 7, WAITING))?;
            tx.add_message("1@g.us", &msg("group", true, 8, WAITING))
        })
        .unwrap();
        assert_eq!(s.waiting(1).unwrap(), [(LID.into(), LID.into(), "lost".into(), 5)]);
        assert!(s.phone_unreadable().unwrap());
        s.write(|tx| tx.add_message(PN, &msg("fine", true, 9, "hi"))).unwrap();
        assert!(!s.phone_unreadable().unwrap(), "the session works again");
    }

    #[test]
    fn pinned_chats_come_first_and_follow_a_person() {
        let s = store();
        s.pin_chat(LID, 5).unwrap();
        s.write(|tx| {
            tx.touch_chat(LID, None, 1, 0)?;
            tx.touch_chat("1@g.us", None, 2, 0)?;
            tx.touch_chat("2@g.us", None, 3, 0)?;
            tx.was_pinned("1@g.us", 6)?;
            tx.link(LID, PN)?;
            tx.was_pinned(PN, 9)
        })
        .unwrap();
        let listed = || s.chats("").unwrap().into_iter().map(|c| (c.jid, c.pinned)).collect::<Vec<_>>();
        assert_eq!(listed(), [("1@g.us".into(), true), (PN.into(), true), ("2@g.us".into(), false)]);
        assert_eq!((s.pinned(PN).unwrap(), s.count_pinned().unwrap()), (Some((LID.into(), 5)), 2));
        s.pin_chat(LID, 0).unwrap();
        assert_eq!(listed()[2], (PN.into(), false));
        assert!(s.pinned(PN).unwrap().is_none());
        assert!(!s.knows_pinned().unwrap());
        s.now_knows_pinned().unwrap();
        assert!(s.knows_pinned().unwrap());
    }

    #[test]
    fn pins_end_and_only_the_newest_three_stay() {
        let s = store();
        let pinned = |now| s.pins(PN, now).unwrap().into_iter().map(|p| p.id).collect::<Vec<_>>();
        s.write(|tx| {
            for (at, id) in ["a", "b", "c", "d"].into_iter().enumerate() {
                tx.add_message(LID, &msg(id, false, 1, "hi"))?;
                tx.pin(LID, id, at as i64, if id == "c" { 50 } else { 100 })?;
            }
            tx.link(LID, PN)
        })
        .unwrap();
        assert_eq!(pinned(10), ["d", "c", "b"]);
        assert_eq!(pinned(50), ["d", "b", "a"]);
        s.write(|tx| tx.pin(PN, "d", 9, 0).and_then(|()| tx.pin(PN, "d", 3, 100)).and_then(|()| tx.revoke(PN, "b", Revoker::Person(PN)))).unwrap();
        assert_eq!(pinned(10), ["c", "a"], "a late copy of the pin or a deleted message must not show");
    }

    #[test]
    fn a_group_message_is_read_once_everyone_read_it() {
        let (s, group, ids, bo) = (store(), "1@g.us", ["m".to_string()], "2@s.whatsapp.net");
        let status = || s.messages(group, 1, "").unwrap()[0].status;
        s.write(|tx| tx.add_message(group, &msg("m", true, 1, "hi"))).unwrap();
        s.set_status(group, "m", SENT).unwrap();
        s.receipt(group, PN, &ids, READ, 5).unwrap();
        assert_eq!(status(), DELIVERED, "others may not have read it");
        s.sent_to(group, "m", &[PN.into(), bo.into()]).unwrap();
        assert_eq!(status(), SENT, "one person does not have it yet");
        s.receipt(group, bo, &ids, DELIVERED, 6).unwrap();
        assert_eq!(status(), DELIVERED);
        s.receipt(group, bo, &ids, READ, 7).unwrap();
        assert_eq!(status(), READ);
        assert_eq!(s.receipts(group, "m").unwrap().len(), 2);
    }

    #[test]
    fn a_receipt_counts_before_its_message_and_for_those_above() {
        let s = store();
        let sent = |id, ts| Msg { status: SENT, ..msg(id, true, ts, "hi") };
        s.receipt(PN, PN, &["b".into()], READ, 9).unwrap();
        s.write(|tx| {
            tx.add_message(PN, &sent("a", 1))?;
            tx.add_message(PN, &sent("b", 2))?;
            tx.add_message(PN, &sent("c", 3))
        })
        .unwrap();
        let seen: Vec<_> = s.messages(PN, 9, "").unwrap().into_iter().map(|m| m.status).collect();
        assert_eq!(seen, [READ, READ, SENT]);
    }

    #[test]
    fn reactions_replace_each_other_and_follow_a_merge() {
        let s = store();
        s.write(|tx| {
            tx.add_message(LID, &msg("m", false, 1, "hi"))?;
            for (sender, emoji, ts) in [(LID, "👍", 5), ("", "🎉", 5), (LID, "❤️", 6), (LID, "too late", 4)] {
                tx.react(LID, "m", sender, emoji, ts)?;
            }
            tx.push_name(LID, "Ana")?;
            tx.link(LID, PN)
        })
        .unwrap();
        let seen = || -> Vec<_> { s.messages(PN, 1, "").unwrap()[0].reactions.iter().map(|r| (r.emoji.clone(), r.name.clone())).collect() };
        assert_eq!(seen(), [("🎉".into(), "You".into()), ("❤️".into(), "Ana".into())]);
        s.write(|tx| tx.react(PN, "m", "", "", 7)).unwrap();
        assert_eq!(seen(), [("❤️".into(), "Ana".into())]);
    }

    #[test]
    fn only_the_author_or_an_admin_deletes_for_everyone() {
        let s = store();
        let (group, other) = ("1@g.us", "15550002222@s.whatsapp.net");
        s.write(|tx| {
            tx.link(LID, PN)?;
            for id in ["a", "b", "c"] {
                tx.add_message(group, &Msg { media: Some(vec![7; 32]), ..msg(id, false, 1, id) })?;
            }
            tx.add_message(group, &msg("mine", true, 1, "mine"))?;
            tx.revoke(group, "a", Revoker::Person(other))?;
            tx.revoke(group, "a", Revoker::Me)?;
            tx.revoke(group, "mine", Revoker::Person(PN))?;
            tx.revoke(group, "b", Revoker::Person(PN))?; // the same person as LID
            tx.revoke(group, "c", Revoker::Admin)?;
            tx.add_message(PN, &msg("dm", true, 1, "dm"))?;
            tx.revoke(PN, "dm", Revoker::Admin)
        })
        .unwrap();
        let texts: Vec<_> = s.messages(group, 9, "").unwrap().into_iter().map(|m| m.text).collect();
        assert_eq!(texts, ["a", "This message was deleted", "An admin deleted this message", "mine"]);
        assert_eq!(s.messages(PN, 9, "").unwrap()[0].text, "dm");
        // A receipt must not turn the note back into a message, and a file in use must stay.
        s.write(|tx| tx.revoke(group, "mine", Revoker::Me)).unwrap();
        s.set_status(group, "mine", READ).unwrap();
        assert_eq!(s.messages(group, 9, "").unwrap()[3].status, DELETED);
        assert!(s.uses_file(&[7; 32]).unwrap());
        s.write(|tx| tx.hide(group, "a")).unwrap();
        assert!(!s.uses_file(&[7; 32]).unwrap());
    }

    #[test]
    fn a_message_deleted_here_stays_away() {
        let s = store();
        s.write(|tx| {
            tx.add_message(PN, &msg("old", false, 1, "old"))?;
            tx.add_message(PN, &msg("new", false, 2, "new"))?;
            tx.touch_chat(PN, None, 2, 2)?;
            tx.hide(PN, "new")?;
            tx.hide(PN, "not here yet")?;
            tx.add_message(PN, &msg("new", false, 2, "again"))?;
            tx.add_message(PN, &msg("not here yet", false, 3, "late"))
        })
        .unwrap();
        assert_eq!(s.messages(PN, 9, "").unwrap().len(), 1);
        assert_eq!(s.chats("").unwrap()[0].preview, "old");
        assert_eq!((s.depth(PN, "old").unwrap(), s.depth(PN, "new").unwrap()), (Some(1), None));
    }

    #[test]
    fn unread_and_account_switch() {
        let s = store();
        s.use_account("me").unwrap();
        s.write(|tx| {
            tx.add_message(PN, &msg("old", false, 1, "old"))?;
            tx.add_message(PN, &msg("new", false, 2, "new"))?;
            tx.add_message(PN, &Msg { status: CALL, ..msg("call", false, 3, "Missed call") })?;
            tx.touch_chat(PN, None, 3, 1)
        })
        .unwrap();
        // The server knows no message with a call's id.
        assert_eq!(s.take_unread(PN).unwrap().unwrap().ids, [(LID.to_string(), "new".to_string())]);
        assert!(s.take_unread(PN).unwrap().is_none());
        s.use_account("me").unwrap();
        assert_eq!(s.chats("").unwrap().len(), 1);
        s.use_account("someone else").unwrap();
        assert!(s.chats("").unwrap().is_empty());
    }

    #[test]
    fn muted_chats_do_not_count_as_unread() {
        let s = store();
        s.write(|tx| {
            tx.touch_chat(PN, None, 1, 2)?;
            tx.touch_chat("1@g.us", None, 1, 5)
        })
        .unwrap();
        assert_eq!((s.all_unread().unwrap(), s.unread(PN).unwrap(), s.unread("none").unwrap()), (7, 2, 0));
        s.mute("1@g.us", i64::MAX).unwrap();
        assert_eq!(s.all_unread().unwrap(), 2);
    }

    #[test]
    fn only_the_author_edits_and_the_last_edit_stays() {
        let s = store();
        let (group, other) = ("1@g.us", "333@s.whatsapp.net");
        s.write(|tx| {
            tx.add_message(group, &msg("theirs", false, 1, "one"))?;
            tx.add_message(group, &msg("mine", true, 2, "two"))
        })
        .unwrap();
        let edit = |id: &str, by, at, text: &str| s.write(|tx| tx.edit(group, id, by, at, |_| Some((text.into(), None)))).unwrap();
        let read = || s.messages(group, 9, "").unwrap().into_iter().map(|m| (m.text, m.edited)).collect::<Vec<_>>();
        edit("theirs", Revoker::Person(other), 5, "forged");
        edit("theirs", Revoker::Me, 5, "forged");
        edit("mine", Revoker::Person(LID), 5, "forged");
        assert_eq!(read(), [("one".into(), false), ("two".into(), false)]);
        edit("theirs", Revoker::Person(LID), 7, "newer");
        edit("theirs", Revoker::Person(LID), 6, "older, but late");
        edit("mine", Revoker::Me, 5, "mine");
        assert_eq!(read(), [("newer".into(), true), ("mine".into(), true)]);
        s.write(|tx| tx.revoke(group, "mine", Revoker::Me)).unwrap();
        edit("mine", Revoker::Me, 9, "back again");
        assert_eq!(read()[1], ("You deleted this message".into(), false));
    }

    #[test]
    fn statuses_last_a_day_and_only_their_author_takes_them_back() {
        let s = store();
        let (now, other) = (STATUS_LIFE + 100, "333@s.whatsapp.net");
        s.write(|tx| {
            for (id, ts) in [("old", 99), ("new", 101), ("gone", 102)] {
                tx.add_message(STATUS, &Msg { status: SENT, ..msg(id, false, ts, id) })?;
                tx.react(STATUS, id, "", "💚", 1)?;
            }
            tx.revoke(STATUS, "new", Revoker::Person(other))?;
            tx.revoke(STATUS, "gone", Revoker::Person(LID))
        })
        .unwrap();
        s.watched(&["new".into()]).unwrap();
        let left = s.statuses(now).unwrap();
        assert_eq!((left.len(), left[0].id.as_str(), left[0].status, left[0].reactions.len()), (1, "new", READ, 1));
        assert!(s.chats("").unwrap().is_empty(), "statuses are no chat");
        assert_eq!(s.end_statuses(now).unwrap().iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["old"]);
        assert_eq!(s.messages(STATUS, 9, "").unwrap().len(), 2);
    }

    #[test]
    fn an_answer_comes_after_what_it_answers() {
        let s = store();
        s.write(|tx| {
            tx.add_message(PN, &msg("question", false, 100, "?"))?;
            // The clock here is 4 seconds behind.
            let ts = tx.time_to_send(PN, 96)?;
            tx.add_message(PN, &msg("answer", true, ts, "!"))?;
            assert_eq!(tx.time_to_send(PN, 130)?, 130);
            Ok(())
        })
        .unwrap();
        let ids: Vec<_> = s.messages(PN, 9, "").unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["question", "answer"]);
    }

    #[test]
    fn reading_on_the_phone_counts_here() {
        let s = store();
        let unread = || s.chats("").unwrap()[0].unread;
        let receive = |id: &str, ts| {
            s.write(|tx| {
                tx.add_message(PN, &msg(id, false, ts, id))?;
                tx.touch_chat(PN, None, ts, 1)
            })
            .unwrap()
        };
        (1..=4).for_each(|ts| receive(&ts.to_string(), ts * 10));
        // The phone names a message, under the person's other address.
        s.write(|tx| tx.link(LID, PN)).unwrap();
        assert!(!s.read_elsewhere(LID, &["2".into()], 99).unwrap());
        assert_eq!(unread(), 2, "newer messages stay unread");
        assert!(!s.read_until(PN, 15).unwrap());
        assert_eq!(unread(), 2, "an old mark arriving late changes nothing");
        assert!(s.read_until(PN, 40).unwrap());
        assert_eq!(unread(), 0);
        receive("5", 50);
        assert!(s.read_elsewhere(PN, &["unknown".into()], 50).unwrap());
        s.write(|tx| {
            tx.add_message(PN, &Msg { status: CALL, ..msg("call", false, 60, "Missed call") })?;
            tx.touch_chat(PN, None, 60, 1)
        })
        .unwrap();
        assert!(!s.read_until(PN, 55).unwrap(), "a call missed later");
        assert!(!s.read_until("nobody@s.whatsapp.net", 50).unwrap());
    }

    #[test]
    fn search_finds_contacts_without_a_chat() {
        let s = store();
        s.write(|tx| tx.saved_name(PN, "Zoë")).unwrap();
        assert!(s.chats("").unwrap().is_empty());
        assert_eq!(s.chats("zoë").unwrap().len(), 1);
        assert_eq!(s.chats("+1555").unwrap().len(), 1);
        assert!(s.chats("bob").unwrap().is_empty());
    }

    #[test]
    fn preview_names_the_sender_and_find_filters() {
        let s = store();
        let group = "1@g.us";
        s.write(|tx| {
            tx.push_name(LID, "Ana")?;
            tx.link(LID, PN)?;
            tx.add_message(group, &msg("1", false, 1, "Lunch?"))?;
            tx.touch_chat(group, Some("Team"), 1, 0)
        })
        .unwrap();
        let chat = &s.chats("").unwrap()[0];
        assert_eq!((chat.preview.as_str(), chat.status), ("Ana: Lunch?", None));
        assert_eq!([LID, PN, "1555@s.whatsapp.net"].map(|jid| s.name(jid).unwrap()), ["Ana", "Ana", "+1555"]);
        s.write(|tx| tx.add_message(group, &msg("2", true, 2, "Yes"))).unwrap();
        let chat = &s.chats("").unwrap()[0];
        assert_eq!((chat.preview.as_str(), chat.status), ("Yes", Some(PENDING)));
        assert_eq!(s.messages(group, 10, "LUNCH").unwrap().len(), 1);
        assert_eq!(s.messages(group, 10, "100%").unwrap().len(), 0);
    }
}
