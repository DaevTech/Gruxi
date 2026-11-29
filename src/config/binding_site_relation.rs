use crate::error;
use serde::{Deserialize, Serialize};
use sqlite::Connection;

use crate::{
    core::database_connection::get_database_connection,
    error::{
        gruxi_error::GruxiError,
        gruxi_error_enums::{DatabaseError, GruxiErrorKind},
    },
    trace,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[allow(unused)]
pub struct BindingSiteRelationship {
    pub binding_id: String,
    pub site_id: String,
}

impl BindingSiteRelationship {
    pub fn new(binding_id: String, site_id: String) -> Self {
        Self { binding_id, site_id }
    }

    pub fn save(&self) -> Result<(), GruxiError> {
        let connection = match get_database_connection() {
            Ok(conn) => conn,
            Err(e) => {
                return Err(GruxiError::new(
                    GruxiErrorKind::Database(DatabaseError::ConnectionFailed),
                    format!("Failed to get database connection: {}", e),
                ));
            }
        };

        match self.save_to_db(&connection) {
            Ok(_) => (),
            Err(e) => {
                return Err(GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), format!("Failed to save binding to DB: {}", e)));
            }
        }

        trace!("Inserted site-binding relationship with content: {:?}", self);

        Ok(())
    }

    fn save_to_db(&self, connection: &Connection) -> Result<(), sqlite::Error> {
        let result = connection
            .prepare("INSERT INTO binding_sites (binding_id, site_id) VALUES (?, ?) ON CONFLICT(binding_id, site_id) DO NOTHING")
            .and_then(|mut statement| {
                statement.bind((1, self.binding_id.as_str()))?;
                statement.bind((2, self.site_id.as_str()))?;
                statement.next().map(|_| ())
            });
        if let Err(e) = result {
            error!("Failed to save default site relationship to binding {}: {}", self.binding_id, e);
        }
        Ok(())
    }
}
