mod common;

#[cfg(feature = "on_prem_cluster_type_tests")]
mod on_prem_cluster_type {
    use crate::common::{
        allocate_env, connect_with_conn_string, disconnect_and_free_dbc_and_env_handles,
    };
    use definitions::AttrOdbcVersion;
    use mongodb::bson::doc;
    use std::panic;
    use std::time::{Duration, Instant};
    use tokio;

    use constants::DRIVER_NAME;
    use std::env;

    #[derive(Debug, Clone, Copy)]
    enum PortType {
        Enterprise,
        Community,
    }

    fn mdb_port(port_type: PortType) -> String {
        let port_var = match port_type {
            PortType::Enterprise => "LOCAL_MDB_PORT_ENT",
            PortType::Community => "LOCAL_MDB_PORT_COM",
        };
        env::var(port_var).unwrap_or_else(|_| panic!("{port_var} is not set"))
    }

    fn connect_for_mdb_test(port_type: PortType) -> Result<(), String> {
        let connection_string = generate_mdb_connection_str(port_type);

        let env_handle = allocate_env(AttrOdbcVersion::SQL_OV_ODBC3);
        match connect_with_conn_string(env_handle, Some(connection_string), true) {
            Ok(_) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn generate_mdb_connection_str(port_type: PortType) -> String {
        let user_name = env::var("LOCAL_MDB_USER").expect("LOCAL_MDB_USER is not set");
        let pwd = env::var("LOCAL_MDB_PWD").expect("LOCAL_MDB_PWD is not set");

        let server = format!("localhost:{}", mdb_port(port_type));

        let db = env::var("ADF_TEST_LOCAL_DB");
        let driver = env::var("ADF_TEST_LOCAL_DRIVER").unwrap_or_else(|_| DRIVER_NAME.to_string());

        let mut connection_string =
            format!("Driver={{{driver}}};USER={user_name};PWD={pwd};SERVER={server};");

        if let Ok(val) = db {
            connection_string.push_str(&format!("DATABASE={};", val));
        }

        connection_string
    }

    async fn run_cluster_type_test(port_type: PortType) -> Result<(), String> {
        let result = panic::catch_unwind(|| connect_for_mdb_test(port_type));

        result.unwrap_or_else(|panic_info| {
            if let Some(s) = panic_info.downcast_ref::<String>() {
                Err(s.clone())
            } else if let Some(s) = panic_info.downcast_ref::<&str>() {
                Err(s.to_string())
            } else {
                Err("Unknown panic occurred".to_string())
            }
        })
    }

    // Tests that connection with community edition fails
    #[tokio::test]
    async fn test_determine_cluster_type_community_fails() {
        let result = run_cluster_type_test(PortType::Community).await;
        assert!(
            result.is_err(),
            "Expected an error for community edition, but got success"
        );
        if let Err(e) = result {
            assert!(e.contains("Unsupported cluster configuration"));
            assert!(
                    e.contains("The driver is intended for use with MongoDB Enterprise edition or Atlas Data Federation"),
                "Unexpected error message for community edition: {}",
                e
            );
        }
    }

    #[tokio::test]
    async fn test_determine_cluster_type_enterprise_succeeds() {
        let result = run_cluster_type_test(PortType::Enterprise).await;
        assert!(
            result.is_ok(),
            "Expected success with enterprise edition, but got an error: {result:?}"
        );
    }

    /// Counts the server connections whose appName contains tag, which the driver adds to its
    /// own appName from the APPNAME attribute. $currentOp lists every connection, idle ones
    /// included since that's what an open client's pool holds. The local mongods run without
    /// --auth, so the observer needs no credentials.
    async fn server_connections(port_type: PortType, tag: &str) -> i32 {
        let observer = mongodb::Client::with_uri_str(format!(
            "mongodb://localhost:{}/?directConnection=true",
            mdb_port(port_type)
        ))
        .await
        .unwrap();
        let mut cursor = observer
            .database("admin")
            .aggregate(vec![
                doc! {"$currentOp": {"allUsers": true, "idleConnections": true}},
                doc! {"$match": {"appName": {"$regex": tag}}},
                doc! {"$count": "n"},
            ])
            .await
            .unwrap();
        // $count gives one {n: <count>} document, or none when nothing matched.
        if cursor.advance().await.unwrap() {
            cursor.deserialize_current().unwrap().get_i32("n").unwrap()
        } else {
            0
        }
    }

    /// The server notices closed sockets a little later, so wait up to 15s for them to go away.
    async fn server_connections_after_close(port_type: PortType, tag: &str) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let count = server_connections(port_type, tag).await;
            if count == 0 || Instant::now() >= deadline {
                return count;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    fn connection_str_with_app_name(port_type: PortType, tag: &str) -> String {
        format!("{}APPNAME={tag};", generate_mdb_connection_str(port_type))
    }

    // Tests that disconnecting closes the connection's client, so connecting and disconnecting
    // repeatedly doesn't build up server connections.
    #[tokio::test]
    async fn test_releases_server_connections_on_disconnect() {
        let tag = "releaseondisconnect";
        for _ in 0..5 {
            let env_handle = allocate_env(AttrOdbcVersion::SQL_OV_ODBC3);
            let conn_handle = connect_with_conn_string(
                env_handle,
                Some(connection_str_with_app_name(PortType::Enterprise, tag)),
                true,
            )
            .unwrap();
            let open = server_connections(PortType::Enterprise, tag).await;
            assert!(
                open > 0,
                "Expected server connections while connected, found {open}"
            );
            disconnect_and_free_dbc_and_env_handles(env_handle, conn_handle);
            assert_eq!(
                0,
                server_connections_after_close(PortType::Enterprise, tag).await
            );
        }
    }

    // Tests that a connection that fails validation closes its client.
    #[tokio::test]
    async fn test_releases_server_connections_on_failed_connect() {
        let tag = "releaseonfailedconnect";
        let env_handle = allocate_env(AttrOdbcVersion::SQL_OV_ODBC3);
        assert!(
            connect_with_conn_string(
                env_handle,
                Some(connection_str_with_app_name(PortType::Community, tag)),
                true,
            )
            .is_err()
        );
        assert_eq!(
            0,
            server_connections_after_close(PortType::Community, tag).await
        );
    }
}
