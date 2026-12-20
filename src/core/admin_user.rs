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
        .prepare("DELETE FROM sessions WHERE username = ?")
        .map_err(|e| format!("Failed to prepare session invalidation statement for user {}: {}", username, e))?;
    stmt.bind((1, username)).map_err(|e| format!("Failed to bind username: {}", e))?;
    stmt.next().map_err(|e| format!("Failed to invalidate sessions for user {}: {}", username, e))?;
    Ok(())
}

pub fn reset_admin_password() -> Result<String, String> {
    let connection = get_database_connection()?;

    let random_password_result = get_random_hashed_password();
    let (random_password, password_hash) = match random_password_result {
        Ok(res) => res,
        Err(_) => {
            return Err("Failed to generate new password".to_string());
        }
    };

    let mut stmt = connection
        .prepare("UPDATE users SET password_hash = ? WHERE username = 'admin'")
        .map_err(|e| format!("Failed to prepare password reset statement: {}", e))?;
    stmt.bind((1, password_hash.as_str())).map_err(|e| format!("Failed to bind password_hash: {}", e))?;
    stmt.next().map_err(|e| format!("Failed to reset admin password: {}", e))?;

    // Invalidate all existing sessions for admin user
    invalidate_sessions_for_user(&connection, "admin")?;

    Ok(random_password)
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

                // Update last login time
                let now = format_admin_timestamp(Timestamp::now());
                drop(statement);
                let mut update_stmt = connection
                    .prepare("UPDATE users SET last_login = ? WHERE id = ?")
                    .map_err(|e| format!("Failed to prepare last login update statement: {}", e))?;
                update_stmt.bind((1, now.as_str())).map_err(|e| format!("Failed to bind last_login: {}", e))?;
                update_stmt.bind((2, id)).map_err(|e| format!("Failed to bind user id: {}", e))?;
                update_stmt.next().map_err(|e| format!("Failed to update last login: {}", e))?;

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

    let session_id = Uuid::new_v4().to_string();
    let token = Uuid::new_v4().to_string();
    let created_at = Timestamp::now();
    let expires_at = created_at + SignedDuration::from_hours(24);

    let session = Session {
        id: session_id.clone(),
        user_id: user.id,
        username: user.username.clone(),
        token: token.clone(),
        expires_at,
        created_at,
    };

    let expires_at_str = format_admin_timestamp(session.expires_at);
    let created_at_str = format_admin_timestamp(session.created_at);

    // Insert new session into database
    let mut stmt = connection
        .prepare("INSERT INTO sessions (id, user_id, username, token, expires_at, created_at) VALUES (?, ?, ?, ?, ?, ?)")
        .map_err(|e| format!("Failed to prepare session insert statement: {}", e))?;
    stmt.bind((1, session.id.as_str())).map_err(|e| format!("Failed to bind session id: {}", e))?;
    stmt.bind((2, session.user_id)).map_err(|e| format!("Failed to bind user_id: {}", e))?;
    stmt.bind((3, session.username.as_str())).map_err(|e| format!("Failed to bind username: {}", e))?;
    stmt.bind((4, session.token.as_str())).map_err(|e| format!("Failed to bind token: {}", e))?;
    stmt.bind((5, expires_at_str.as_str())).map_err(|e| format!("Failed to bind expires_at: {}", e))?;
    stmt.bind((6, created_at_str.as_str())).map_err(|e| format!("Failed to bind created_at: {}", e))?;
    stmt.next().map_err(|e| format!("Failed to create session: {}", e))?;

    info!("Created session for user: {}", user.username);
    Ok(session)
}

pub fn verify_session_token(token: &str) -> Result<Option<Session>, String> {
    let connection = get_database_connection()?;

    // Clean up expired sessions first
    cleanup_expired_sessions(&connection)?;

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
    // Verify old password first
    let user = match authenticate_user(username, old_password, true) {
        Ok(Some(u)) => u,
        Ok(None) => return Ok(false),
        Err(e) => return Err(e),
    };

    let new_password_hash = bcrypt::hash(new_password, bcrypt::DEFAULT_COST).map_err(|e| format!("Failed to hash password: {}", e))?;

    let connection = get_database_connection()?;

    let mut stmt = connection
        .prepare("UPDATE users SET password_hash = ? WHERE id = ?")
        .map_err(|e| format!("Failed to prepare password update statement: {}", e))?;
    stmt.bind((1, new_password_hash.as_str())).map_err(|e| format!("Failed to bind new password hash: {}", e))?;
    stmt.bind((2, user.id)).map_err(|e| format!("Failed to bind user id: {}", e))?;
    stmt.next().map_err(|e| format!("Failed to update password: {}", e))?;

    // Invalidate all existing sessions for this user
    invalidate_sessions_for_user(&connection, username)?;

    info!("Password changed for user: {}", username);
    Ok(true)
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
