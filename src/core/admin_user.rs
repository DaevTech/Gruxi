use crate::{
    error, info,
    logging::syslog::{LogType, format_log_entry},
};
use jiff::{SignedDuration, Timestamp, tz::Offset};
use random_password_generator::generate_password;
use serde::{Deserialize, Serialize};
use sqlite::Connection;
use uuid::Uuid;

use crate::core::database_connection::get_database_connection;

#[derive(Debug, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub created_at: Timestamp,
    pub last_login: Option<Timestamp>,
    pub is_active: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub user_id: i64,
    pub username: String,
    pub token: String,
    pub expires_at: Timestamp,
    pub created_at: Timestamp,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

pub(crate) fn format_admin_timestamp(timestamp: Timestamp) -> String {
    // SQLite compares session expiry as text. Match the UTC offset and fractional precision of existing rows.
    let nanos = timestamp.subsec_nanosecond();
    let precision = if nanos == 0 {
        0
    } else if nanos % 1_000_000 == 0 {
        3
    } else if nanos % 1_000 == 0 {
        6
    } else {
        9
    };
    format!("{:.*}", precision, timestamp.display_with_offset(Offset::UTC))
}

pub fn create_unauthenticated_admin_session() -> Option<Session> {
    // Fetch admin user from database
    let user_result = authenticate_user("admin", "", false);
    let user = match user_result {
        Ok(Some(u)) => u,
        Ok(None) => {
            error!("Failed to fetch admin user for unauthenticated session: active admin user not found");
            return None;
        }
        Err(e) => {
            error!("Failed to fetch admin user for unauthenticated session: {}", e);
            return None;
        }
    };

    // Create session for admin user
    let session_result = create_session(&user);
    match session_result {
        Ok(session) => Some(session),
        Err(e) => {
            error!("Failed to create session for admin user: {}", e);
            None
        }
    }
}

pub fn create_default_admin_user(connection: &Connection) -> Result<(), String> {
    // Check if admin user already exists
    let mut statement = connection
        .prepare("SELECT COUNT(*) FROM users WHERE username = 'admin'")
        .map_err(|e| format!("Failed to prepare admin check statement: {}", e))?;

    let admin_exists = match statement.next() {
        Ok(sqlite::State::Row) => {
            let count: i64 = statement.read(0).unwrap_or(0);
            count > 0
        }
        _ => false,
    };

    let mut need_to_clear_sessions = false;

    if !admin_exists {
        let random_password_result = get_random_hashed_password();
        let (random_password, password_hash) = match random_password_result {
            Ok(res) => res,
            Err(_) => {
                return Err("Failed to generate new password".to_string());
            }
        };

        let created_at = format_admin_timestamp(Timestamp::now());

        let mut insert_stmt = connection
            .prepare("INSERT INTO users (username, password_hash, created_at, is_active) VALUES (?, ?, ?, 1)")
            .map_err(|e| format!("Failed to prepare admin user insert statement: {}", e))?;
        insert_stmt.bind((1, "admin")).map_err(|e| format!("Failed to bind username: {}", e))?;
        insert_stmt.bind((2, password_hash.as_str())).map_err(|e| format!("Failed to bind password_hash: {}", e))?;
        insert_stmt.bind((3, created_at.as_str())).map_err(|e| format!("Failed to bind created_at: {}", e))?;
        insert_stmt.next().map_err(|e| format!("Failed to create default admin user: {}", e))?;

        // We print the error message to stdout, but do not log it to the syslog since the password is sensitive information
        let admin_log_password_message = format!("Default admin user created with username 'admin' and password '{}'", random_password);
        let formatted_message = format_log_entry(&LogType::Info, admin_log_password_message);
        println!("{}", formatted_message);

        need_to_clear_sessions = true;
    }

    if need_to_clear_sessions {
        // Invalidate all existing sessions for admin user
        invalidate_sessions_for_user(connection, "admin")?;
    }

    Ok(())
}

fn invalidate_sessions_for_user(connection: &Connection, username: &str) -> Result<(), String> {
    let mut stmt = connection
        .prepare("DELETE FROM sessions WHERE user_id = (SELECT id FROM users WHERE username = ?)")
        .map_err(|e| format!("Failed to prepare session invalidation statement for user {}: {}", username, e))?;
    stmt.bind((1, username)).map_err(|e| format!("Failed to bind username: {}", e))?;
    stmt.next().map_err(|e| format!("Failed to invalidate sessions for user {}: {}", username, e))?;
    Ok(())
}

pub fn reset_admin_password() -> Result<String, String> {
    let random_password_result = get_random_hashed_password();
    let (random_password, password_hash) = match random_password_result {
        Ok(res) => res,
        Err(_) => {
            return Err("Failed to generate new password".to_string());
        }
    };

    if replace_password(&get_database_connection()?, "admin", &password_hash, None)? {
        Ok(random_password)
    } else {
        Err("Admin user not found".to_string())
    }
}

fn get_random_hashed_password() -> Result<(String, String), ()> {
    let random_password = generate_password(true, true, false, 20);
    let password_hash_result = bcrypt::hash(&random_password, bcrypt::DEFAULT_COST);
    let password_hash = match password_hash_result {
        Ok(hash) => hash,
        Err(_) => {
            error!("Failed to hash password");
            return Err(());
        }
    };
    Ok((random_password, password_hash))
}

pub fn authenticate_user(username: &str, password: &str, should_check_password: bool) -> Result<Option<User>, String> {
    let connection = get_database_connection()?;
    authenticate_user_on(&connection, username, password, should_check_password)
}

fn authenticate_user_on(connection: &Connection, username: &str, password: &str, should_check_password: bool) -> Result<Option<User>, String> {
    let mut statement = connection
        .prepare("SELECT id, username, password_hash, created_at, last_login, is_active FROM users WHERE username = ? AND is_active = 1")
        .map_err(|e| format!("Failed to prepare authentication statement: {}", e))?;

    statement.bind((1, username)).map_err(|e| format!("Failed to bind username: {}", e))?;

    match statement.next().map_err(|e| format!("Failed to execute authentication query: {}", e))? {
        sqlite::State::Row => {
            let id: i64 = statement.read(0).map_err(|e| format!("Failed to read user id: {}", e))?;
            let db_username: String = statement.read(1).map_err(|e| format!("Failed to read username: {}", e))?;
            let password_hash: String = statement.read(2).map_err(|e| format!("Failed to read password hash: {}", e))?;
            let created_at_str: String = statement.read(3).map_err(|e| format!("Failed to read created_at: {}", e))?;
            let last_login_str: Option<String> = statement.read(4).map_err(|e| format!("Failed to read last_login: {}", e))?;
            let is_active: i64 = statement.read(5).map_err(|e| format!("Failed to read is_active: {}", e))?;
            let is_active = is_active != 0;
            drop(statement);

            // Verify password
            let password_valid = if should_check_password {
                bcrypt::verify(password, &password_hash).map_err(|e| format!("Failed to verify password: {}", e))?
            } else {
                true
            };

            if password_valid {
                let created_at = created_at_str.parse::<Timestamp>().map_err(|e| format!("Failed to parse created_at: {}", e))?;

                let last_login = last_login_str
                    .map(|login_str| login_str.parse::<Timestamp>())
                    .transpose()
                    .map_err(|e| format!("Failed to parse last_login: {}", e))?;

                Ok(Some(User {
                    id,
                    username: db_username,
                    password_hash,
                    created_at,
                    last_login,
                    is_active,
                }))
            } else {
                Ok(None) // Invalid password
            }
        }
        sqlite::State::Done => Ok(None), // User not found
    }
}

pub fn create_session(user: &User) -> Result<Session, String> {
    let connection = get_database_connection()?;
    create_session_if_current(&connection, user)?.ok_or_else(|| "Credentials changed before session creation".to_string())
}

pub(crate) fn authenticate_and_create_session(login: &LoginRequest) -> Result<Option<Session>, String> {
    let connection = get_database_connection()?;
    let Some(user) = authenticate_user_on(&connection, &login.username, &login.password, true)? else {
        return Ok(None);
    };
    create_session_if_current(&connection, &user)
}

fn create_session_if_current(connection: &Connection, user: &User) -> Result<Option<Session>, String> {
    let created_at = Timestamp::now();
    let session = Session {
        id: Uuid::new_v4().to_string(),
        user_id: user.id,
        username: user.username.clone(),
        token: Uuid::new_v4().to_string(),
        expires_at: created_at + SignedDuration::from_hours(24),
        created_at,
    };

    let expires_at_str = format_admin_timestamp(session.expires_at);
    let created_at_str = format_admin_timestamp(session.created_at);

    let created = write_transaction(connection, || {
        cleanup_expired_sessions(connection)?;

        // Every password write generates a fresh salted hash. Compare the verified hash under the write lock.
        let mut insert = connection
            .prepare(
                "INSERT INTO sessions (id, user_id, username, token, expires_at, created_at)
             SELECT ?, id, username, ?, ?, ? FROM users WHERE id = ? AND username = ? AND password_hash = ? AND is_active = 1",
            )
            .map_err(|e| format!("Failed to prepare session insert: {e}"))?;
        insert.bind((1, session.id.as_str())).map_err(|e| format!("Failed to bind session id: {e}"))?;
        insert.bind((2, session.token.as_str())).map_err(|e| format!("Failed to bind token: {e}"))?;
        insert.bind((3, expires_at_str.as_str())).map_err(|e| format!("Failed to bind expires_at: {e}"))?;
        insert.bind((4, created_at_str.as_str())).map_err(|e| format!("Failed to bind created_at: {e}"))?;
        insert.bind((5, user.id)).map_err(|e| format!("Failed to bind user id: {e}"))?;
        insert.bind((6, user.username.as_str())).map_err(|e| format!("Failed to bind username: {e}"))?;
        insert.bind((7, user.password_hash.as_str())).map_err(|e| format!("Failed to bind verified password hash: {e}"))?;
        insert.next().map_err(|e| format!("Failed to create session: {e}"))?;
        if connection.change_count() == 0 {
            return Ok(false);
        }

        let mut update = connection
            .prepare("UPDATE users SET last_login = ? WHERE id = ?")
            .map_err(|e| format!("Failed to prepare last login update: {e}"))?;
        update.bind((1, created_at_str.as_str())).map_err(|e| format!("Failed to bind last_login: {e}"))?;
        update.bind((2, user.id)).map_err(|e| format!("Failed to bind user id: {e}"))?;
        update.next().map_err(|e| format!("Failed to update last login: {e}"))?;
        Ok(true)
    })?;
    if created {
        info!("Created session for user: {}", user.username);
    }
    Ok(created.then_some(session))
}

pub fn verify_session_token(token: &str) -> Result<Option<Session>, String> {
    let connection = get_database_connection()?;
    verify_session_token_on(&connection, token)
}

fn verify_session_token_on(connection: &Connection, token: &str) -> Result<Option<Session>, String> {
    let mut statement = connection
        .prepare("SELECT id, user_id, username, token, expires_at, created_at FROM sessions WHERE token = ?")
        .map_err(|e| format!("Failed to prepare session verification statement: {}", e))?;

    statement.bind((1, token)).map_err(|e| format!("Failed to bind session token: {}", e))?;

    match statement.next().map_err(|e| format!("Failed to execute session verification query: {}", e))? {
        sqlite::State::Row => {
            let id: String = statement.read(0).map_err(|e| format!("Failed to read session id: {}", e))?;
            let user_id: i64 = statement.read(1).map_err(|e| format!("Failed to read user_id: {}", e))?;
            let username: String = statement.read(2).map_err(|e| format!("Failed to read username: {}", e))?;
            let session_token: String = statement.read(3).map_err(|e| format!("Failed to read token: {}", e))?;
            let expires_at_str: String = statement.read(4).map_err(|e| format!("Failed to read expires_at: {}", e))?;
            let created_at_str: String = statement.read(5).map_err(|e| format!("Failed to read created_at: {}", e))?;

            let expires_at = expires_at_str.parse::<Timestamp>().map_err(|e| format!("Failed to parse expires_at: {}", e))?;
            let created_at = created_at_str.parse::<Timestamp>().map_err(|e| format!("Failed to parse created_at: {}", e))?;

            // Check if session is still valid (not expired)
            if expires_at > Timestamp::now() {
                Ok(Some(Session {
                    id,
                    user_id,
                    username,
                    token: session_token,
                    expires_at,
                    created_at,
                }))
            } else {
                Ok(None) // Session expired
            }
        }
        sqlite::State::Done => Ok(None), // Session not found
    }
}

pub fn invalidate_session(token: &str) -> Result<bool, String> {
    let connection = get_database_connection()?;

    // First check if session exists
    let mut statement = connection
        .prepare("SELECT COUNT(*) FROM sessions WHERE token = ?")
        .map_err(|e| format!("Failed to prepare session check statement: {}", e))?;

    statement.bind((1, token)).map_err(|e| format!("Failed to bind session token: {}", e))?;

    let session_exists = match statement.next().map_err(|e| format!("Failed to execute session check query: {}", e))? {
        sqlite::State::Row => {
            let count: i64 = statement.read(0).map_err(|e| format!("Failed to read session count: {}", e))?;
            count > 0
        }
        sqlite::State::Done => false,
    };

    if session_exists {
        drop(statement);
        let mut delete_stmt = connection
            .prepare("DELETE FROM sessions WHERE token = ?")
            .map_err(|e| format!("Failed to prepare session delete statement: {}", e))?;
        delete_stmt.bind((1, token)).map_err(|e| format!("Failed to bind token for delete: {}", e))?;
        delete_stmt.next().map_err(|e| format!("Failed to delete session: {}", e))?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn change_user_password(username: &str, old_password: &str, new_password: &str) -> Result<bool, String> {
    let connection = get_database_connection()?;
    let Some(user) = authenticate_user_on(&connection, username, old_password, true)? else {
        return Ok(false);
    };
    let new_password_hash = bcrypt::hash(new_password, bcrypt::DEFAULT_COST).map_err(|e| format!("Failed to hash password: {}", e))?;
    let changed = replace_password(&connection, username, &new_password_hash, Some(user.password_hash.as_str()))?;
    if changed {
        info!("Password changed for user: {}", username);
    }
    Ok(changed)
}

fn replace_password(connection: &Connection, username: &str, new_hash: &str, expected_hash: Option<&str>) -> Result<bool, String> {
    write_transaction(connection, || {
        // A password change must still match the old credential. A CLI reset can replace the current one unconditionally.
        let mut stmt = connection
            .prepare("UPDATE users SET password_hash = ? WHERE username = ? AND (?3 IS NULL OR (password_hash = ?3 AND is_active = 1))")
            .map_err(|e| format!("Failed to prepare password update: {e}"))?;
        stmt.bind((1, new_hash)).map_err(|e| format!("Failed to bind new password hash: {e}"))?;
        stmt.bind((2, username)).map_err(|e| format!("Failed to bind username: {e}"))?;
        stmt.bind((3, expected_hash)).map_err(|e| format!("Failed to bind expected password hash: {e}"))?;
        stmt.next().map_err(|e| format!("Failed to update password: {e}"))?;
        if connection.change_count() == 0 {
            return Ok(false);
        }
        invalidate_sessions_for_user(connection, username)?;
        Ok(true)
    })
}

fn write_transaction<T>(connection: &Connection, operation: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    connection.execute("BEGIN IMMEDIATE").map_err(|e| format!("Failed to begin admin database transaction: {e}"))?;
    let result = operation().and_then(|value| {
        connection.execute("COMMIT").map_err(|e| format!("Failed to commit admin database transaction: {e}"))?;
        Ok(value)
    });
    if result.is_err() {
        let _ = connection.execute("ROLLBACK");
    }
    result
}

fn cleanup_expired_sessions(connection: &Connection) -> Result<(), String> {
    let now = format_admin_timestamp(Timestamp::now());
    let mut stmt = connection
        .prepare("DELETE FROM sessions WHERE expires_at < ?")
        .map_err(|e| format!("Failed to prepare expired sessions cleanup statement: {}", e))?;
    stmt.bind((1, now.as_str())).map_err(|e| format!("Failed to bind expiration time: {}", e))?;
    stmt.next().map_err(|e| format!("Failed to cleanup expired sessions: {}", e))?;

    Ok(())
}

pub fn cleanup_all_expired_sessions() -> Result<u64, String> {
    let connection = get_database_connection()?;

    // First count the expired sessions
    let now = format_admin_timestamp(Timestamp::now());
    let mut statement = connection
        .prepare("SELECT COUNT(*) FROM sessions WHERE expires_at < ?")
        .map_err(|e| format!("Failed to prepare expired sessions count statement: {}", e))?;

    statement.bind((1, now.as_str())).map_err(|e| format!("Failed to bind expiration time: {}", e))?;

    let expired_count = match statement.next().map_err(|e| format!("Failed to execute expired sessions count query: {}", e))? {
        sqlite::State::Row => {
            let count: i64 = statement.read(0).map_err(|e| format!("Failed to read expired sessions count: {}", e))?;
            count as u64
        }
        sqlite::State::Done => 0,
    };

    // Drop statement before using connection again
    drop(statement);

    // Delete expired sessions
    let mut delete_stmt = connection
        .prepare("DELETE FROM sessions WHERE expires_at < ?")
        .map_err(|e| format!("Failed to prepare expired sessions delete statement: {}", e))?;
    delete_stmt.bind((1, now.as_str())).map_err(|e| format!("Failed to bind expiration time: {}", e))?;
    delete_stmt.next().map_err(|e| format!("Failed to cleanup expired sessions: {}", e))?;

    if expired_count > 0 {
        info!("Cleaned up {} expired sessions", expired_count);
    }

    Ok(expired_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::database_schema::DatabaseSchema;

    fn seed_admin(connection: &Connection) -> String {
        for sql in DatabaseSchema::new().init_sql {
            if sql.starts_with("CREATE TABLE IF NOT EXISTS users ") || sql.starts_with("CREATE TABLE IF NOT EXISTS sessions ") {
                connection.execute(sql).unwrap();
            }
        }
        let hash = bcrypt::hash("old-password", 4).unwrap();
        let mut insert = connection
            .prepare("INSERT INTO users (username, password_hash, created_at) VALUES ('admin', ?, '2026-01-02T03:04:05+00:00')")
            .unwrap();
        insert.bind((1, hash.as_str())).unwrap();
        insert.next().unwrap();
        hash
    }

    fn session_count(connection: &Connection) -> i64 {
        let mut stmt = connection.prepare("SELECT COUNT(*) FROM sessions").unwrap();
        assert_eq!(stmt.next().unwrap(), sqlite::State::Row);
        stmt.read(0).unwrap()
    }

    #[tokio::test]
    async fn reset_rejects_a_login_that_verified_before_the_password_changed() {
        let path = std::env::temp_dir().join(format!("gruxi-credentials-{}.db", Uuid::new_v4()));
        let login_connection = sqlite::open(&path).unwrap();
        let reset_connection = sqlite::open(&path).unwrap();
        let old_hash = seed_admin(&login_connection);
        let verified = authenticate_user_on(&login_connection, "admin", "old-password", true).unwrap().unwrap();
        assert!(create_session_if_current(&login_connection, &verified).unwrap().is_some());

        // Complete the reset on another connection while the next login is paused after verification.
        let new_hash = bcrypt::hash("new-password", 4).unwrap();
        assert!(replace_password(&reset_connection, "admin", &new_hash, None).unwrap());
        assert!(create_session_if_current(&login_connection, &verified).unwrap().is_none());
        assert!(!replace_password(&login_connection, "admin", &old_hash, Some(&old_hash)).unwrap());
        assert_eq!(session_count(&login_connection), 0);

        let current = authenticate_user_on(&login_connection, "admin", "new-password", true).unwrap().unwrap();
        assert!(create_session_if_current(&login_connection, &current).unwrap().is_some());
        drop(reset_connection);
        drop(login_connection);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn revocation_failure_rolls_back_password_change_and_reset() {
        let connection = sqlite::open(":memory:").unwrap();
        let old_hash = seed_admin(&connection);
        let verified = authenticate_user_on(&connection, "admin", "old-password", true).unwrap().unwrap();
        assert!(create_session_if_current(&connection, &verified).unwrap().is_some());
        connection
            .execute("CREATE TRIGGER reject_revocation BEFORE DELETE ON sessions BEGIN SELECT RAISE(FAIL, 'revocation failure'); END")
            .unwrap();

        let new_hash = bcrypt::hash("new-password", 4).unwrap();
        for expected in [Some(old_hash.as_str()), None] {
            let error = replace_password(&connection, "admin", &new_hash, expected).unwrap_err();
            assert!(error.contains("revocation failure"));
            assert!(authenticate_user_on(&connection, "admin", "old-password", true).unwrap().is_some());
            assert_eq!(session_count(&connection), 1);
        }
    }

    #[tokio::test]
    async fn verification_remains_read_only_and_rejects_expired_sessions() {
        let path = std::env::temp_dir().join(format!("gruxi-sessions-{}.db", Uuid::new_v4()));
        let connection = sqlite::open(&path).unwrap();
        connection.execute("PRAGMA journal_mode=WAL").unwrap();
        seed_admin(&connection);
        let user = authenticate_user_on(&connection, "admin", "old-password", true).unwrap().unwrap();
        let valid = create_session_if_current(&connection, &user).unwrap().unwrap();
        let expired = create_session_if_current(&connection, &user).unwrap().unwrap();
        let mut statement = connection.prepare("UPDATE sessions SET expires_at = '2000-01-01T00:00:00+00:00' WHERE token = ?").unwrap();
        statement.bind((1, expired.token.as_str())).unwrap();
        statement.next().unwrap();
        drop(statement);

        let writer = sqlite::open(&path).unwrap();
        writer.execute("BEGIN IMMEDIATE").unwrap();
        let mut reader = sqlite::open(&path).unwrap();
        reader.set_busy_timeout(500).unwrap();
        reader.execute("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;").unwrap();
        assert!(verify_session_token_on(&reader, &valid.token).unwrap().is_some());
        assert!(verify_session_token_on(&reader, &expired.token).unwrap().is_none());
        assert!(verify_session_token_on(&reader, "missing").unwrap().is_none());
        drop(reader);
        writer.execute("ROLLBACK").unwrap();

        assert!(create_session_if_current(&connection, &user).unwrap().is_some());
        assert_eq!(session_count(&connection), 2);
        assert!(verify_session_token_on(&connection, &expired.token).unwrap().is_none());
        drop(writer);
        drop(connection);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn admin_timestamps_match_existing_database_values() {
        let existing = [
            "2026-01-02T03:04:05+00:00",
            "2026-01-02T03:04:05.001+00:00",
            "2026-01-02T03:04:05.001002+00:00",
            "2026-01-02T03:04:05.001002003+00:00",
            "2026-01-02T03:04:06+00:00",
        ];
        for value in existing {
            assert_eq!(format_admin_timestamp(value.parse().unwrap()), value);
        }
        let cutoff = format_admin_timestamp("2026-01-02T03:04:05.001001Z".parse().unwrap());
        assert!(existing[1] < cutoff.as_str());
        assert!(existing[2] > cutoff.as_str());
    }
}
