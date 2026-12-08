use constants::{
    FUNCTION_SEQUENCE_ERROR, GENERAL_ERROR, INVALID_CURSOR_STATE, INVALID_DESCRIPTOR_INDEX,
    NO_DSN_OR_DRIVER, OPERATION_CANCELLED, OdbcState, TIMEOUT_EXPIRED, UNABLE_TO_CONNECT,
};
use mongodb::error::{ErrorKind, WriteFailure};
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct QueryDiagnostics {
    pub query: String,
    pub schema: String,
    pub translation: String,
}

impl QueryDiagnostics {
    pub fn new(query: String, schema: String, translation: String) -> Self {
        Self {
            query,
            schema,
            translation,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Error, Debug, Clone)]
pub enum Error {
    #[error("Column index {0} out of bounds")]
    ColIndexOutOfBounds(u16),
    #[error("Trying to access collection metadata failed with: {0}")]
    CollectionCursorUpdate(mongodb::error::Error),
    #[error("Getting metadata for collection '{0}' failed with error: {1}")]
    CollectionDeserialization(String, mongodb::bson::de::Error),
    #[error("Retrieving information for database failed with error: {0}")]
    DatabaseVersionRetreival(mongodb::error::Error),
    #[error("Getting database metadata failed with error: {0}")]
    DatabaseVersionDeserialization(mongodb::bson::de::Error),
    #[error("Setting connection options failed with error: {0}")]
    InvalidClientOptions(mongodb::error::Error),
    #[error("Invalid cursor state: cursor not advanced")]
    InvalidCursorState,
    #[error("{0}")]
    InvalidResultSetJsonSchema(&'static str),
    #[error("Invalid Uri: {0}")]
    InvalidUriFormat(String),
    #[error("Field '{0}' schema missing BSON type")]
    MissingFieldBsonType(String),
    #[error("Invalid connection string. Parse error: {0}")]
    MongoParseConnectionString(mongodb::error::Error),
    #[error("No database provided for query")]
    NoDatabase,
    #[error("Query was cancelled")]
    QueryCancelled,
    #[error("Getting query result failed with error: {0}")]
    QueryCursorUpdate(mongodb::error::Error),
    #[error("Getting metadata for query failed with error: {0}")]
    QueryDeserialization(mongodb::bson::de::Error),
    #[error("Trying to execute query failed with error: {0:?}")]
    QueryExecutionFailed(mongodb::error::Error),
    #[error("Trying to generate the schema catalog failed with error: {0:?}")]
    SchemaCatalogGenerationFailed(mongodb::error::Error),
    #[error("Trying to read the results for the schema catalog failed with error: {0:?}")]
    SchemaCatalogResultFailed(mongodb::error::Error),
    #[error("Unknown column '{0}' in result set schema")]
    UnknownColumn(String),
    #[error("Error retrieving metadata for field {0}.{1}")]
    MetadataAccess(String, String),
    #[error("Error retrieving data for field {0}: {1}")]
    ValueAccess(String, mongodb::bson::document::ValueAccessError),
    #[error("Missing connection {0}")]
    MissingConnection(&'static str),
    #[error("Unsupported cluster configuration: {0}")]
    UnsupportedClusterConfiguration(String),
    #[error("Unsupported operation {0}")]
    UnsupportedOperation(&'static str),
    #[error("Statement not executed")]
    StatementNotExecuted,
    #[error("The mongosql translate command `{0}` failed. Error message: `{1}`.")]
    MongoSQLCommandFailed(&'static str, String),
    #[error("The client app_name is empty. However, this shouldn't be possible.")]
    EmptyAppName,
    #[error(
        "The mongosql Translation `pipeline` should be an array; however this was not the case."
    )]
    TranslationPipelineNotArray,
    #[error(
        "The mongosql Translation `pipeline` array should only contain Documents; however, a non-document bson-type was encountered."
    )]
    TranslationPipelineArrayContainsNonDocument,
    #[error(
        "Multiple Documents were returned when getting the schema; however, only one was expected."
    )]
    MultipleSchemaDocumentsReturned(usize),
    #[error("The buildInfo command failed with the following error: `{0}`")]
    BuildInfoCmdExecutionFailed(mongodb::error::Error),
    #[error("Library path error: {0}")]
    LibraryPathError(String),
    // SQL interface status gate failures. The messages are user-facing and must never
    // contain marker material (token, payload, or signature); details are logged at warn level.
    #[error(
        "Unable to determine SQL Interface status for this cluster. Verify that the SQL interface is enabled for your cluster and retry. If the error persists, please contact MongoDB support at https://support.mongodb.com"
    )]
    SqlInterfaceUnavailable,
    #[error(
        "SQL Interface is disabled for this cluster. Enable the SQL Interface for your cluster on Atlas and retry. Contact your admin if necessary."
    )]
    SqlInterfaceDisabled,
    #[error(
        "SQL Interface status for this cluster could not be validated. For more details, enable logging with warn level minimum. Contact MongoDB support at https://support.mongodb.com if you need help."
    )]
    SqlInterfaceStatusInvalid,
    #[error(
        "Unable to read SQL Interface status for this cluster: {0}. Please contact MongoDB support at https://support.mongodb.com"
    )]
    SqlInterfaceStatusReadFailed(mongodb::error::Error),
}

impl Error {
    /// Whether logging in failed: the server rejected the login, or the OIDC callback couldn't
    /// get a token. The driver logs in whenever it opens a connection, so this checks the
    /// wrapped driver error rather than which step failed.
    pub(crate) fn is_login_failure(&self) -> bool {
        self.driver_error().is_some_and(|e| {
            matches!(e.kind.as_ref(), ErrorKind::Authentication { .. })
                || e.get_custom::<crate::oidc_auth::Error>().is_some()
        })
    }

    /// The driver error this wraps, if any.
    fn driver_error(&self) -> Option<&mongodb::error::Error> {
        // No `_` arm, so a new variant that wraps a driver error can't be missed.
        match self {
            Error::CollectionCursorUpdate(e)
            | Error::DatabaseVersionRetreival(e)
            | Error::InvalidClientOptions(e)
            | Error::MongoParseConnectionString(e)
            | Error::QueryCursorUpdate(e)
            | Error::QueryExecutionFailed(e)
            | Error::SchemaCatalogGenerationFailed(e)
            | Error::SchemaCatalogResultFailed(e)
            | Error::BuildInfoCmdExecutionFailed(e)
            | Error::SqlInterfaceStatusReadFailed(e) => Some(e),
            Error::ColIndexOutOfBounds(_)
            | Error::CollectionDeserialization(_, _)
            | Error::DatabaseVersionDeserialization(_)
            | Error::InvalidCursorState
            | Error::InvalidResultSetJsonSchema(_)
            | Error::InvalidUriFormat(_)
            | Error::MissingFieldBsonType(_)
            | Error::NoDatabase
            | Error::QueryCancelled
            | Error::QueryDeserialization(_)
            | Error::UnknownColumn(_)
            | Error::MetadataAccess(_, _)
            | Error::ValueAccess(_, _)
            | Error::MissingConnection(_)
            | Error::UnsupportedClusterConfiguration(_)
            | Error::UnsupportedOperation(_)
            | Error::StatementNotExecuted
            | Error::MongoSQLCommandFailed(_, _)
            | Error::EmptyAppName
            | Error::TranslationPipelineNotArray
            | Error::TranslationPipelineArrayContainsNonDocument
            | Error::MultipleSchemaDocumentsReturned(_)
            | Error::LibraryPathError(_)
            | Error::SqlInterfaceUnavailable
            | Error::SqlInterfaceDisabled
            | Error::SqlInterfaceStatusInvalid => None,
        }
    }

    pub fn get_sql_state(&self) -> OdbcState<'_> {
        match self {
            Error::CollectionCursorUpdate(err)
            | Error::DatabaseVersionRetreival(err)
            | Error::InvalidClientOptions(err)
            | Error::QueryCursorUpdate(err)
            | Error::QueryExecutionFailed(err)
            | Error::SchemaCatalogGenerationFailed(err)
            | Error::SchemaCatalogResultFailed(err)
            | Error::SqlInterfaceStatusReadFailed(err) => {
                if matches!(err.kind.as_ref(), ErrorKind::Io(io_err) if io_err.kind() == std::io::ErrorKind::TimedOut)
                {
                    return TIMEOUT_EXPIRED;
                }
                GENERAL_ERROR
            }
            Error::InvalidUriFormat(_) => UNABLE_TO_CONNECT,
            Error::MongoParseConnectionString(_) => UNABLE_TO_CONNECT,
            Error::SqlInterfaceUnavailable
            | Error::SqlInterfaceDisabled
            | Error::SqlInterfaceStatusInvalid => UNABLE_TO_CONNECT,
            Error::NoDatabase => NO_DSN_OR_DRIVER,
            Error::ColIndexOutOfBounds(_) => INVALID_DESCRIPTOR_INDEX,
            Error::InvalidCursorState => INVALID_CURSOR_STATE,
            Error::CollectionDeserialization(_, _)
            | Error::DatabaseVersionDeserialization(_)
            | Error::InvalidResultSetJsonSchema(_)
            | Error::MissingConnection(_)
            | Error::MissingFieldBsonType(_)
            | Error::QueryDeserialization(_)
            | Error::UnknownColumn(_)
            | Error::ValueAccess(_, _)
            | Error::UnsupportedClusterConfiguration(_)
            | Error::UnsupportedOperation(_)
            | Error::MongoSQLCommandFailed(_, _)
            | Error::EmptyAppName
            | Error::TranslationPipelineNotArray
            | Error::TranslationPipelineArrayContainsNonDocument
            | Error::MultipleSchemaDocumentsReturned(_)
            | Error::MetadataAccess(_, _)
            | Error::BuildInfoCmdExecutionFailed(_) => GENERAL_ERROR,
            Error::StatementNotExecuted => FUNCTION_SEQUENCE_ERROR,
            Error::QueryCancelled => OPERATION_CANCELLED,
            Error::LibraryPathError(_) => GENERAL_ERROR,
        }
    }

    pub fn code(&self) -> i32 {
        // using `match` instead of `if let` in case we add future variants
        match self {
            Error::CollectionCursorUpdate(m)
            | Error::DatabaseVersionRetreival(m)
            | Error::InvalidClientOptions(m)
            | Error::QueryCursorUpdate(m)
            | Error::QueryExecutionFailed(m)
            | Error::SchemaCatalogResultFailed(m)
            | Error::SchemaCatalogGenerationFailed(m)
            | Error::SqlInterfaceStatusReadFailed(m)
            | Error::MongoParseConnectionString(m) => match m.kind.as_ref() {
                ErrorKind::Command(command_error) => command_error.code,
                ErrorKind::Write(WriteFailure::WriteConcernError(wc_error)) => wc_error.code,
                ErrorKind::BulkWrite(bulk_error) => bulk_error
                    .write_errors
                    .iter()
                    // invoking the axiom of choice here ;)
                    .last()
                    .map_or(0, |(_, e)| e.code),
                _ => 0,
            },
            Error::ColIndexOutOfBounds(_)
            | Error::CollectionDeserialization(_, _)
            | Error::DatabaseVersionDeserialization(_)
            | Error::InvalidCursorState
            | Error::InvalidResultSetJsonSchema(_)
            | Error::InvalidUriFormat(_)
            | Error::MissingConnection(_)
            | Error::MissingFieldBsonType(_)
            | Error::NoDatabase
            | Error::QueryCancelled
            | Error::QueryDeserialization(_)
            | Error::UnknownColumn(_)
            | Error::ValueAccess(_, _)
            | Error::UnsupportedOperation(_)
            | Error::UnsupportedClusterConfiguration(_)
            | Error::StatementNotExecuted
            | Error::MongoSQLCommandFailed(_, _)
            | Error::EmptyAppName
            | Error::TranslationPipelineNotArray
            | Error::TranslationPipelineArrayContainsNonDocument
            | Error::LibraryPathError(_)
            | Error::MultipleSchemaDocumentsReturned(_)
            | Error::BuildInfoCmdExecutionFailed(_)
            | Error::SqlInterfaceUnavailable
            | Error::SqlInterfaceDisabled
            | Error::SqlInterfaceStatusInvalid
            | Error::MetadataAccess(_, _) => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn oidc_callback_failure_is_login_failure() {
        let e = mongodb::error::Error::custom(crate::oidc_auth::Error::Timedout);
        assert!(Error::SqlInterfaceStatusReadFailed(e).is_login_failure());
    }

    #[test]
    fn other_failures_are_not_login_failures() {
        let io = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        assert!(!Error::QueryExecutionFailed(io.into()).is_login_failure());
        assert!(!Error::SqlInterfaceDisabled.is_login_failure());
    }
}
