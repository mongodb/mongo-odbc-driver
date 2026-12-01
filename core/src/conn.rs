use crate::cluster_type::{MongoClusterType, determine_cluster_type};
use crate::odbc_uri::UserOptions;
use crate::util::run_command_with_retry;
use crate::{Error, err::Result};
use crate::{MongoQuery, TypeMode};
use mongodb::{
    Client,
    bson::{Bson, UuidRepresentation, doc},
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::runtime::Runtime;

/// A connection to the server. Each one owns its Client, and shutdown() closes it.
#[derive(Debug)]
#[repr(C)]
pub struct MongoConnection {
    /// The mongo DB client
    pub client: Client,
    /// Number of seconds to wait for any request on the connection to complete before returning to
    /// the application.
    /// Comes from SQL_ATTR_CONNECTION_TIMEOUT if set. Used any time there is a time out in a
    /// situation not associated with query execution or login.
    pub operation_timeout: Option<Duration>,
    /// The UuidRepresentation to use for this connection.
    pub uuid_repr: Option<UuidRepresentation>,

    /// the tokio runtime
    pub runtime: Arc<Runtime>,

    /// client cluster type. Valid types are AtlasDataFederation and Enterprise
    pub cluster_type: MongoClusterType,
}

impl MongoConnection {
    /// Creates a new MongoConnection with the given settings and runs a command to make
    /// sure that the MongoConnection is valid.
    ///
    /// The operation will timeout if it takes more than loginTimeout seconds. This timeout is
    /// delegated to the mongo rust driver.
    ///
    /// The initial current database if provided should come from SQL_ATTR_CURRENT_CATALOG
    /// and will take precedence over the database setting specified in the uri if any.
    /// The initial operation time if provided should come from and will take precedence over the
    /// setting specified in the uri if any.
    pub fn connect(
        mut user_options: UserOptions,
        current_db: Option<String>,
        operation_timeout: Option<u32>,
        login_timeout: Option<u32>,
        type_mode: TypeMode,
        mut runtime: Option<Runtime>,
        max_string_length: Option<u16>,
    ) -> Result<Self> {
        let runtime = Arc::new(runtime.take().unwrap_or_else(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }));

        user_options.client_options.connect_timeout =
            login_timeout.map(|to| Duration::new(u64::from(to), 0));
        let UserOptions {
            client_options,
            uuid_representation,
            oidc_identity,
        } = user_options;

        // A connection's OIDC login may be why it failed, so don't hand that to the next connection.
        let forget_login = || {
            if let Some(identity) = &oidc_identity {
                crate::oidc_auth::forget_login(identity);
            }
        };

        let client = {
            // the Client Topology uses tokio::spawn, so we need a guard here.
            let _guard = runtime.enter();
            runtime.block_on(async { Client::with_options(client_options) })
        };
        let client = match client {
            Ok(client) => client,
            Err(e) => {
                forget_login();
                return Err(Error::InvalidClientOptions(e));
            }
        };

        let mut connection = MongoConnection {
            client,
            operation_timeout: operation_timeout.map(|to| Duration::new(u64::from(to), 0)),
            uuid_repr: uuid_representation,
            runtime,
            // set by validate()
            cluster_type: MongoClusterType::UnknownTarget,
        };
        if let Err(e) = connection.validate(current_db, type_mode, max_string_length) {
            // The caller never gets this connection, so close its Client.
            forget_login();
            let _ = connection.shutdown();
            return Err(e);
        }
        Ok(connection)
    }

    /// Checks that the cluster is supported and the connection works, and sets the cluster type.
    fn validate(
        &mut self,
        current_db: Option<String>,
        type_mode: TypeMode,
        max_string_length: Option<u16>,
    ) -> Result<()> {
        // The Atlas dedicated cluster name derived from `hello.me`. `None` means the host is not
        // an Atlas dedicated cluster.
        let atlas_cluster_name = self.runtime.block_on(async {
            crate::sql_interface_status::resolve_atlas_cluster_name(&self.client).await
        })?;

        let type_of_cluster = self
            .runtime
            .block_on(async { determine_cluster_type(&self.client).await })?;
        match type_of_cluster {
            MongoClusterType::AtlasDataFederation => {}
            MongoClusterType::Enterprise => {
                // Atlas SQL Direct Cluster SQL interface status gate. This runs for
                // every logical connection so that a cluster toggled off in Atlas is rejected by
                // the next connection rather than riding on a cached decision. It only applies to
                // Atlas dedicated clusters; `atlas_cluster_name` is `None` for on-prem /
                // self-managed Enterprise hosts (which have no marker), and the gate is skipped.
                // ADF is unaffected.
                self.runtime.block_on(async {
                    crate::sql_interface_status::verify_sql_interface_enabled(
                        &self.client,
                        atlas_cluster_name.as_deref(),
                    )
                    .await
                })?;
            }
            MongoClusterType::Community => {
                // Community edition is not supported
                return Err(Error::UnsupportedClusterConfiguration(
                    "Community edition detected. The driver is intended for use with MongoDB Enterprise edition or Atlas Data Federation.".to_string(),
                ));
            }
            MongoClusterType::UnknownTarget => {
                return Err(Error::UnsupportedClusterConfiguration(
                    "Unknown cluster/target type detected. The driver is intended for use with MongoDB Enterprise edition or Atlas Data Federation.".to_string(),
                ));
            }
        }
        self.cluster_type = type_of_cluster;

        // Verify that the connection is working and the user has access to the default DB
        // ADF is supposed to check permissions on this
        MongoQuery::prepare(
            self,
            current_db,
            None,
            "select 1",
            type_mode,
            max_string_length,
        )?;

        Ok(())
    }

    /// Closes the connection's Client by dropping it and its Runtime, which cancels the Client's
    /// tasks and closes its sockets, so the server releases its connections. The server expires
    /// the sessions and cursors the Client didn't get to end.
    ///
    /// This doesn't use Client::shutdown(): for a mongodb+srv:// URI it waits for the SRV
    /// polling task to wake from its sleep (the record's TTL, at least 60s), which would hang
    /// SQLDisconnect. See RUST-2562.
    // TODO RUST-2562: once that's fixed, call Client::shutdown() with a timeout before dropping,
    // so the server gets endSessions and killCursors.
    pub fn shutdown(self) -> Result<()> {
        drop(self);
        Ok(())
    }

    /// Gets the server version the client is connected to.
    pub fn get_server_version(&self) -> Result<String> {
        self.runtime.block_on(async {
            let db = self.client.database("admin");
            let cmd_res = run_command_with_retry(&db, doc! {"buildInfo": 1})
                .await
                .map_err(Error::DatabaseVersionRetreival)?;
            let build_info: BuildInfoResult = mongodb::bson::from_document(cmd_res)
                .map_err(Error::DatabaseVersionDeserialization)?;
            if let Some(datalake) = build_info.data_lake {
                Ok(datalake.version)
            } else {
                Ok(build_info.version)
            }
        })
    }

    /// cancels all queries for a given statement id
    pub fn cancel_queries_for_statement(&self, statement_id: Bson) -> Result<bool> {
        // because there are so many awaits in this function, the bulk of the function is wrapped in a block_on
        self.runtime.block_on(async {
            // use $currentOp and match the comment field to identify any queries issued by the current statement
            let current_ops_pipeline = vec![
                doc! {"$currentOp": {}},
                doc! {"$match": {"command.comment": statement_id}},
            ];
            let admin_db = self.client.database("admin");
            let mut cursor = admin_db
                .aggregate(current_ops_pipeline)
                .await
                .map_err(Error::QueryExecutionFailed)?;

            // iterate through the results and kill the operations
            while cursor.advance().await.map_err(Error::QueryCursorUpdate)? {
                let operation = cursor
                    .deserialize_current()
                    .map_err(Error::QueryCursorUpdate)?;
                if let Some(operation_id) = operation.get("opid") {
                    let killop_doc = doc! { "killOp": 1, "op": operation_id};
                    run_command_with_retry(&admin_db, killop_doc)
                        .await
                        .map_err(Error::QueryExecutionFailed)?;
                }
            }
            Ok(true)
        })
    }
}

// Struct representing the response for a buildInfo command.
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Default)]
struct BuildInfoResult {
    pub version: String,
    #[serde(rename = "dataLake")]
    pub data_lake: Option<DataLakeBuildInfo>,
}

// Auxiliary struct representing part of the response for a buildInfo command.
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Default)]
struct DataLakeBuildInfo {
    pub version: String,
    #[serde(rename = "gitVersion")]
    pub git_version: String,
    pub date: String,
}
