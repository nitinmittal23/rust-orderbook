use sqlx::PgConnection;

use crate::persistence::postgres::users::{self, UserRecord};

#[derive(Clone)]
pub struct CreateUser {
    pub(crate) display_name: String,
    pub(crate) email: String,
}

impl CreateUser {
    pub fn new(display_name: &str, email: &str) -> Result<Self, UserServiceError> {
        let display_name = display_name.trim();
        if display_name.is_empty() || display_name.contains('\0') {
            return Err(UserServiceError::InvalidDisplayName);
        }

        let email = email.trim().to_ascii_lowercase();
        if email.is_empty() || email.contains('\0') {
            return Err(UserServiceError::InvalidEmail);
        }

        Ok(Self {
            display_name: display_name.to_owned(),
            email,
        })
    }
}

#[derive(Debug)]
pub enum UserServiceError {
    InvalidDisplayName,
    InvalidEmail,
    EmailAlreadyExists,
    Database(sqlx::Error),
}

fn map_user_insert_error(error: sqlx::Error) -> UserServiceError {
    match &error {
        sqlx::Error::Database(database_error)
            if database_error.code().as_deref() == Some("23505")
                && database_error.constraint() == Some("users_email_key") =>
        {
            UserServiceError::EmailAlreadyExists
        }

        _ => UserServiceError::Database(error),
    }
}

pub(crate) async fn persist_user(
    connection: &mut PgConnection,
    command: &CreateUser,
) -> Result<UserRecord, UserServiceError> {
    users::insert(connection, &command.display_name, &command.email)
        .await
        .map_err(map_user_insert_error)
}
