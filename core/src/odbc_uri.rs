use crate::err::{Error, Result};
use crate::oidc_auth::{OidcIdentity, SharedLogin};
use bson::Bson;
use constants::{DEFAULT_APP_NAME, DRIVER_SHORT_NAME};
use lazy_static::lazy_static;
use mongodb::{
    bson::UuidRepresentation,
    error::ErrorKind,
    options::{
        AuthMechanism, ClientOptions, ConnectionString, Credential, DriverInfo, HostInfo,
        ResolverConfig, ServerAddress,
    },
};
use once_cell::sync::OnceCell;
use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};
use shared_sql_utils::Dsn;
use std::collections::HashMap;
use std::str::FromStr;

const EMPTY_URI_ERROR: &str = "URI must not be empty";
const INVALID_ATTR_FORMAT_ERROR: &str = "all URI attributes must be of the form keyword=value";
const MISSING_CLOSING_BRACE_ERROR: &str = "attribute value beginning with '{' must end with '}'";

pub const DATABASE: &str = "database";
pub const DRIVER: &str = "driver";
pub const DSN: &str = "dsn";
pub const PASSWORD: &str = "password";
pub const PWD: &str = "pwd";
pub const SERVER: &str = "server";
pub const USER: &str = "user";
pub const UID: &str = "uid";
pub const URI: &str = "uri";
pub const APPNAME: &str = "appname";
pub const LOGLEVEL: &str = "loglevel";
pub const SIMPLE_TYPES_ONLY: &str = "simple_types_only";
pub const ENABLE_MAX_STRING_LENGTH: &str = "enable_max_string_length";

const POWERBI_CONNECTOR: &str = "powerbi-connector";

const URI_KWS: &[&str] = &[URI];
const USER_KWS: &[&str] = &[UID, USER];
const PWD_KWS: &[&str] = &[PASSWORD, PWD];
const SERVER_KWS: &[&str] = &[SERVER];

lazy_static! {
    static ref KEYWORDS: RegexSet = RegexSetBuilder::new(
        [
            DATABASE,
            DRIVER,
            DSN,
            PASSWORD,
            PWD,
            SERVER,
            USER,
            UID,
            URI,
            APPNAME,
            LOGLEVEL,
            SIMPLE_TYPES_ONLY,
            ENABLE_MAX_STRING_LENGTH,
        ]
        .into_iter()
        .map(|x| "^".to_string() + x + "$")
        .collect::<Vec<_>>()
    )
    .case_insensitive(true)
    .build()
    .unwrap();
    static ref AUTH_SOURCE_REGEX: Regex = RegexBuilder::new(r#"[&?]authSource=(?P<source>[^&]*)"#)
        .case_insensitive(true)
        .build()
        .unwrap();
    static ref AUTH_MECHANISM_REGEX: Regex =
        RegexBuilder::new(r#"[&?]authMechanism=(?P<mechanism>[^&]*)"#)
            .case_insensitive(true)
            .build()
            .unwrap();
    static ref USERNAME_PASSWORD_REGEX: Regex = Regex::new(r#"(^.*)@.*/?(.*)?"#).unwrap();
}

// Cache for the resolver configuration to use on Windows.
// This is calculated once on first use and reused thereafter.
// - None: The default resolver has not been initialized,
// - Some(true): Use Cloudflare,
// - Some(false): Use default resolver.
static WINDOWS_RESOLVER_CONFIG: OnceCell<bool> = OnceCell::new();

#[derive(Debug, Clone, PartialEq)]
pub struct UserOptions {
    pub client_options: ClientOptions,
    pub uuid_representation: Option<UuidRepresentation>,
    /// The shared login an OIDC human flow connection uses.
    pub oidc_login: Option<SharedLogin>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ODBCUri(HashMap<String, String>);

impl std::ops::Deref for ODBCUri {
    type Target = HashMap<String, String>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Helper function to parse ClientOptions with the appropriate DNS resolver.
/// On Windows, tries Cloudflare DNS first and falls back to default hickory-resolver on DNS errors.
/// The resolver choice is cached after the first successful determination.
async fn parse_client_options_with_resolver(uri: &str) -> mongodb::error::Result<ClientOptions> {
    if cfg!(target_os = "windows") {
        // Check if we've already determined which resolver to use
        if let Some(&use_cloudflare) = WINDOWS_RESOLVER_CONFIG.get() {
            // Use the cached resolver config
            return if use_cloudflare {
                log::debug!("DNS resolver is Cloudflare.");
                match ClientOptions::parse(uri)
                    .resolver_config(ResolverConfig::cloudflare())
                    .await
                {
                    Err(e) if matches!(e.kind.as_ref(), ErrorKind::DnsResolve { .. }) => {
                        // Cloudflare could be temporarily unavailable, fall back to default resolver if it fails.
                        log::warn!(
                            "Transient failure. DNS resolution failed with Cloudflare DNS: `{}`. Falling back to default hickory-resolver.",
                            e
                        );
                        ClientOptions::parse(uri).await
                    }
                    other => other,
                }
            } else {
                log::debug!("DNS resolver is hickory-resolver.");
                ClientOptions::parse(uri).await
            };
        }

        // First time: try Cloudflare DNS and fall back to Hickory if Cloudflare fails
        log::info!("Determining DNS resolver to use on Windows.");
        log::info!(
            "Default DNS resolver is Cloudflare DNS. Falling back to default hickory-resolver if failing."
        );
        match ClientOptions::parse(uri)
            .resolver_config(ResolverConfig::cloudflare())
            .await
        {
            Err(e) if matches!(e.kind.as_ref(), ErrorKind::DnsResolve { .. }) => {
                log::warn!(
                    "DNS resolution failed with Cloudflare DNS: `{}`. Setting default DNS resolver to hickory-resolver.",
                    e
                );
                // Cache the decision to use default resolver for future calls
                let _ = WINDOWS_RESOLVER_CONFIG.set(false);
                ClientOptions::parse(uri).await
            }
            other => {
                // Cache the decision to use Cloudflare for future calls
                let _ = WINDOWS_RESOLVER_CONFIG.set(true);
                other
            }
        }
    } else {
        log::debug!("Default DNS resolver is hickory-resolver.");
        ClientOptions::parse(uri).await
    }
}

fn transform_keyword(keyword: &str) -> String {
    match keyword {
        UID => USER.to_string(),
        USER => USER.to_string(),
        PWD => PASSWORD.to_string(),
        PASSWORD => PASSWORD.to_string(),
        _ => keyword.to_string(),
    }
}

impl ODBCUri {
    pub fn new(odbc_uri: String) -> Result<ODBCUri> {
        if odbc_uri.is_empty() {
            return Err(Error::InvalidUriFormat(EMPTY_URI_ERROR.to_string()));
        }
        let mut ret = ODBCUri::process_uri(odbc_uri.clone())?;
        if ret.get(DSN).is_some() {
            let mut dsn_opts = Dsn::from_attribute_string(&odbc_uri);
            dsn_opts = dsn_opts.from_private_profile_string().unwrap();
            ret = ODBCUri::process_uri(format!("{odbc_uri};{}", dsn_opts.to_connection_string()))?;
        }
        Ok(ret)
    }

    fn process_uri(odbc_uri: String) -> Result<ODBCUri> {
        let mut input = odbc_uri;
        let mut ret = ODBCUri(HashMap::new());
        while let Some((keyword, value, rest)) = ODBCUri::get_next_attribute(input)? {
            // if attributes are repeated, the first is the one that is kept.

            ret.0.entry(transform_keyword(&keyword)).or_insert(value);
            if rest.is_none() {
                break;
            }
            input = rest.unwrap();
        }
        Ok(ret)
    }

    fn get_next_attribute(odbc_uri: String) -> Result<Option<(String, String, Option<String>)>> {
        // clean up any extra semi-colons
        let index = odbc_uri.find(|c| c != ';');
        // these are just trailing semis on the URI
        if index.is_none() {
            return Ok(None);
        }
        let odbc_uri = odbc_uri.get(index.unwrap()..).unwrap();
        // find the first '=' sign, '=' does not appear in any keywords, so this is safe.
        let (keyword, rest) = odbc_uri.split_at(
            odbc_uri
                .find('=')
                .ok_or_else(|| Error::InvalidUriFormat(INVALID_ATTR_FORMAT_ERROR.to_string()))?,
        );
        // remove the leading '=' sign.
        let rest = rest.get(1..).unwrap();
        if !KEYWORDS.is_match(keyword) {
            return Err(Error::InvalidUriFormat(format!(
                "'{keyword}' is not a valid URI keyword"
            )));
        }
        let (value, rest) = if rest.starts_with('{') {
            let rest = rest
                .get(1..)
                .ok_or_else(|| Error::InvalidUriFormat(MISSING_CLOSING_BRACE_ERROR.to_string()))?;
            ODBCUri::handle_braced_value(rest)?
        } else {
            ODBCUri::handle_unbraced_value(rest)?
        };
        Ok(Some((keyword.to_lowercase(), value, rest)))
    }

    fn handle_braced_value(input: &str) -> Result<(String, Option<String>)> {
        let mut after_brace = false;
        // This is a simple two state state machine. Either the previous character was '}'
        // or it is not. When the previous character was '}' and we have reached the end
        // of the input or the current character is ';', we have found the entire value for
        // this attribute.
        for (i, c) in input.char_indices() {
            if after_brace && c == ';' {
                let mut rest = input.get(i + 1..);
                if rest.unwrap() == "" {
                    rest = None;
                }
                return Ok((
                    input.get(0..i - 1).unwrap().to_string(),
                    rest.map(String::from),
                ));
            }
            if c == '}' {
                if i + 1 == input.len() {
                    return Ok((input.get(0..i).unwrap().to_string(), None));
                }
                after_brace = true
            } else {
                after_brace = false
            }
        }
        Err(Error::InvalidUriFormat(
            MISSING_CLOSING_BRACE_ERROR.to_string(),
        ))
    }

    fn handle_unbraced_value(input: &str) -> Result<(String, Option<String>)> {
        let index = input.find(';');
        if index.is_none() {
            return Ok((input.to_string(), None));
        }
        let (value, rest) = input.split_at(index.unwrap());
        if rest.len() == 1 {
            return Ok((value.to_string(), None));
        }
        Ok((value.to_string(), rest.get(1..).map(String::from)))
    }

    // get_attribute will return the first value with a given one of the names passed, assuming all names,
    // without modifying internal state.
    pub fn get_attribute(&self, names: &[&str]) -> Option<&String> {
        for name in names.iter() {
            if let Some(value) = self.0.get(*name) {
                return Some(value);
            }
        }
        None
    }

    // remove will remove the first value with a given one of the names passed, assuming all names
    // are synonyms.
    pub fn remove(&mut self, names: &[&str]) -> Option<String> {
        for name in names.iter() {
            let ret = self.0.remove(*name);
            if ret.is_some() {
                return ret;
            }
        }
        None
    }

    // remove_or_else is the same as remove but with a default thunk.
    pub fn remove_or_else(&mut self, f: impl Fn() -> String, names: &[&str]) -> String {
        self.remove(names).unwrap_or_else(f)
    }

    // remove_mandatory_attribute will find an attribute that must exist and transfer ownership to
    // the caller. It accepts a slice of names that will be checked in order for names that are
    // synonyms (e.g., uid and user are both viable attribute names for a user). If both names
    // exist, it will only find the first.
    fn remove_mandatory_attribute(&mut self, names: &[&str]) -> Result<String> {
        self.remove(names).ok_or_else(|| {
            if names.len() == 1 {
                Error::InvalidUriFormat(format!(
                    "{} is required for a valid Mongo ODBC Uri",
                    names[0]
                ))
            } else {
                Error::InvalidUriFormat(format!(
                    "One of {names:?} is required for a valid Mongo ODBC Uri"
                ))
            }
        })
    }

    // Helper to finalize and adjust ClientOptions
    // Takes in a ClientOptions mutable reference, applies server/source overrides,
    // app name and driver info and adjusts credentials based on the selected auth mechanism.
    // srv_host is the SRV record the hosts were resolved from, if any. Returns the identity whose
    // login an OIDC human flow connection shares.
    fn finalize_client_options(
        &mut self,
        opts: &mut ClientOptions,
        server: Option<&str>,
        source: Option<&str>,
        srv_host: Option<&str>,
    ) -> Result<Option<SharedLogin>> {
        let mut oidc_login = None;
        // Merge or create credentials based on attributes vs URI (non-destructive lookup)
        if let Some(creds) = opts.credential.as_mut() {
            // user name set as attribute should supercede mongo uri
            if let Some(user) = self.get_attribute(USER_KWS).cloned() {
                creds.username = Some(user);
            }
            // password set as attribute should supercede mongo uri
            if let Some(pwd) = self.get_attribute(PWD_KWS).cloned() {
                creds.password = Some(pwd);
            }
            Self::check_client_opts_credentials(opts)?;
        } else {
            // if the credentials were not set in the mongo uri, then user and pwd are _required_ to be
            // set as attributes (non-destructive validation).
            let user = self.get_attribute(USER_KWS).cloned().ok_or_else(|| {
                Error::InvalidUriFormat(format!(
                    "One of {:?} is required for a valid Mongo ODBC Uri",
                    USER_KWS
                ))
            })?;
            let pwd = self.get_attribute(PWD_KWS).cloned().ok_or_else(|| {
                Error::InvalidUriFormat(format!(
                    "One of {:?} is required for a valid Mongo ODBC Uri",
                    PWD_KWS
                ))
            })?;
            opts.credential = Some(Credential::builder().username(user).password(pwd).build());
        }

        // Apply server and authSource overrides
        Self::set_server_and_source(opts, server, source)?;

        // App name and driver info handling (non-destructive APPNAME)
        let app_name = {
            let odbc_app = self.get_attribute(&[APPNAME]).cloned();
            let mongo_app = opts.app_name.take();
            Some(
                vec![odbc_app, mongo_app]
                    .into_iter()
                    .flatten()
                    .fold(DEFAULT_APP_NAME.to_string(), |acc, x| format!("{acc}|{x}")),
            )
        };
        let driver_name = self.handle_driver_info(app_name.as_ref().unwrap());
        opts.app_name = app_name;
        opts.driver_info = Some(driver_name);

        // Post-process credentials based on mechanism
        match opts.credential.as_ref().unwrap().mechanism.as_ref() {
            Some(AuthMechanism::MongoDbX509) => {
                opts.credential.as_mut().unwrap().username = None;
                opts.credential.as_mut().unwrap().password = None;
            }
            Some(AuthMechanism::MongoDbOidc) => {
                // Logins are shared by cluster and user. Key on an SRV record rather than its
                // hosts, which can differ between lookups.
                let hosts = match srv_host {
                    Some(host) => vec![format!("srv:{host}")],
                    None => opts.hosts.iter().map(ToString::to_string).collect(),
                };
                let cred = opts.credential.as_mut().unwrap();
                // Unset the password and username if they are empty strings.
                // This is to accommodate tools like Power BI that require adding empty username and password fields.
                // Note: OIDC (OpenID Connect) never uses a password.
                cred.password = None;
                cred.username = cred
                    .username
                    .as_ref()
                    .and_then(|x| if x.is_empty() { None } else { Some(x.clone()) });
                let identity = OidcIdentity::new(hosts, cred.username.clone());
                let (callback, login) = crate::oidc_auth::human_callback_for(identity);
                cred.oidc_callback = callback;
                oidc_login = Some(login);
                // Clients sharing a login authenticate under the callback's lock. A background
                // pool fill could hold it on a runtime nobody is driving, blocking the others.
                if opts.min_pool_size.take().is_some_and(|n| n > 0) {
                    log::warn!("minPoolSize is ignored for MONGODB-OIDC connections");
                }
            }
            #[cfg(not(target_os = "windows"))]
            Some(AuthMechanism::Gssapi) => {
                opts.credential.as_mut().unwrap().password = None;
            }
            _ => {}
        }

        Ok(oidc_login)
    }

    // try_into_client_options converts this ODBCUri to a mongo_uri String. It will
    // remove all the attributes necessary to make a mongo_uri. This is destructive!
    pub async fn try_into_client_options(&mut self) -> Result<UserOptions> {
        let uri = self.remove(URI_KWS);
        if let Some(uri) = uri {
            return self.handle_uri(&uri).await;
        }
        self.handle_no_uri().await
    }

    fn check_client_opts_credentials(client_options: &ClientOptions) -> Result<()> {
        let client_credentials = client_options
            .credential
            .as_ref()
            .expect("credential must be set before validation");
        let auth_mechanism = client_credentials
            .mechanism
            .as_ref()
            .unwrap_or(&AuthMechanism::ScramSha256);

        // X509 and Kerberos (GSSAPI) do not require username and password as part of client options.
        // X509 does not specify username/pass in the URI because auth is done with a client cert
        // GSSAPI specifies username/pass in the uri, so it doesn't need to be specified in attributes.
        if auth_mechanism == &AuthMechanism::MongoDbX509 || auth_mechanism == &AuthMechanism::Gssapi
        {
            return Ok(());
        }

        if client_credentials.username.is_none() {
            // OIDC only requires username when Azure is the environment.
            let is_oidc_and_azure_environment = auth_mechanism == &AuthMechanism::MongoDbOidc
                && client_credentials
                    .mechanism_properties
                    .as_ref()
                    .and_then(|props| props.get("ENVIRONMENT"))
                    .is_some_and(|v| v == &Bson::String("azure".to_string()));

            if is_oidc_and_azure_environment || auth_mechanism != &AuthMechanism::MongoDbOidc {
                log::warn!(
                    "No {USER_KWS:?} provided with an Azure managed identity. If you are encountering connection issue, you might need to set it to the client ID of the managed identity or the application ID of the service principal."
                );
            }
        }
        if client_credentials.password.is_none() {
            // OIDC doesn't require password either.
            if auth_mechanism != &AuthMechanism::MongoDbOidc {
                return Err(Error::InvalidUriFormat(format!(
                    "One of {PWD_KWS:?} is required for a valid Mongo ODBC Uri when the authication mechanism is {:?}",
                    auth_mechanism
                )));
            }
        }
        Ok(())
    }

    fn set_server_and_source(
        opts: &mut ClientOptions,
        server: Option<&str>,
        source: Option<&str>,
    ) -> Result<()> {
        // server should supercede that specified in the uri, if specified.
        if let Some(server) = server {
            opts.hosts = vec![ServerAddress::parse(server).map_err(Error::InvalidClientOptions)?];
        }
        if let Some(src) = source {
            opts.credential.as_mut().unwrap().source = Some(src.to_string());
        }
        Ok(())
    }

    fn split_uri(uri: &str) -> Result<(&str, &str)> {
        // find the index of the protocol separator
        // if it's not there, it's an error anyway
        let index = uri.find("://");
        if index.is_none() {
            return Err(Error::InvalidUriFormat(format!(
                "Invalid URI: {uri} does not contain `://` after protocol"
            )));
        }
        // split the uri into the protocol and the rest of the uri
        // safe to unwrap because we know the index is there
        let (protocol, rest) = uri.split_at(index.unwrap() + "://".len());
        Ok((protocol, rest))
    }

    fn contains_username_and_or_password(in_str: &str) -> bool {
        USERNAME_PASSWORD_REGEX.is_match(in_str)
    }

    /// construct_uri_for_parsing will construct a URI that can be parsed by the MongoDB driver if the
    /// the authMechanism is one of the following: SCRAM-SHA-1, SCRAM-SHA-256, or PLAIN. If the
    /// authMechanism is not one of these, the URI will be returned as is.
    fn construct_uri_for_parsing(&mut self, uri: &str) -> Result<String> {
        // if the uri already contains a username and (optionally) a password, we don't need to do anything
        if Self::contains_username_and_or_password(uri) {
            return Ok(uri.to_string());
        }
        if let Some(mechanism) = AUTH_MECHANISM_REGEX
            .captures(uri)
            .and_then(|cap| cap.name("mechanism").map(|s| s.as_str()))
        {
            match AuthMechanism::from_str(mechanism.to_uppercase().as_str()) {
                Ok(mechanism) => match mechanism {
                    AuthMechanism::ScramSha1
                    | AuthMechanism::ScramSha256
                    | AuthMechanism::Plain => self.inject_username_and_password_into_uri(uri),
                    _ => Ok(uri.to_string()),
                },
                Err(_) => Ok(uri.to_string()),
            }
        } else {
            // no authentication mechanism specified in the URI, so we'll treat it as an authless connection
            Ok(uri.to_string())
        }
    }

    fn inject_username_and_password_into_uri(&mut self, uri: &str) -> Result<String> {
        let (protocol, rest) = Self::split_uri(uri)?;

        // We inject a dummy username and password, so that this URI works with `ClientOptions::parse(uri)`.
        // If there was no username and password in the URI, the parse function would fail. Additionally, we
        // don't inject the actual username and password because that will be handled by `finalize_client_options` later.
        // Also, if we inject the actual username and password here, we risk putting a reserved character in the URI, which
        // will cause a `must be URL encoded` error.
        Ok(format!("{protocol}dummy_username:dummy_password@{rest}"))
    }

    async fn handle_uri(&mut self, uri: &str) -> Result<UserOptions> {
        let server = self.remove(SERVER_KWS);
        let source = AUTH_SOURCE_REGEX
            .captures(uri)
            .and_then(|cap| cap.name("source").map(|s| s.as_str()));

        // trust-dns-resolver has a performance issue on windows, so we'll use cloudflare's resolver
        // instead of the system resolver
        // https://github.com/mongodb/mongo-rust-driver?tab=readme-ov-file#windows-dns-note
        let uri = &self.construct_uri_for_parsing(uri)?;
        let mut client_options = parse_client_options_with_resolver(uri)
            .await
            .map_err(Error::InvalidClientOptions)?;

        // Extract UUID representation from the connection string before finalizing options
        let conn_str = ConnectionString::parse(uri).map_err(Error::InvalidClientOptions)?;
        let uuid_representation = conn_str.uuid_representation;
        // SERVER replaces the hosts an SRV record would resolve to.
        let srv_host = match conn_str.host_info {
            HostInfo::DnsRecord(host) if server.is_none() => Some(host),
            _ => None,
        };

        // Finalize primary client options
        let oidc_login = self.finalize_client_options(
            &mut client_options,
            server.as_deref(),
            source,
            srv_host.as_deref(),
        )?;

        Ok(UserOptions {
            client_options,
            uuid_representation,
            oidc_login,
        })
    }

    async fn handle_no_uri(&mut self) -> Result<UserOptions> {
        let user = self.remove_mandatory_attribute(USER_KWS)?;
        let pwd = self.remove_mandatory_attribute(PWD_KWS)?;
        let server = self.remove_mandatory_attribute(SERVER_KWS)?;
        // Build a basic connection string from provided attributes
        let dummy_uri = format!("mongodb://{}", server);

        // Parse primary client options, using Cloudflare resolver on Windows
        let mut client_options = parse_client_options_with_resolver(&dummy_uri)
            .await
            .map_err(Error::InvalidClientOptions)?;
        client_options.hosts =
            vec![ServerAddress::parse(&server).map_err(Error::InvalidClientOptions)?];
        client_options.credential =
            Some(Credential::builder().username(user).password(pwd).build());

        // Finalize primary client options (server override, app/driver info, mechanism tweaks)
        let oidc_login =
            self.finalize_client_options(&mut client_options, Some(server.as_str()), None, None)?;
        Ok(UserOptions {
            client_options,
            uuid_representation: None,
            oidc_login,
        })
    }

    // handle_driver_info sets the driver name correctly for telemetry purposes.
    // In all instances, it will append "mongodb-odbc" to the driver name. If
    // the APPNAME ODBC URI property is provided and contains "powerbi-connector",
    // it will also append "powerbi-connector"
    // APPNAME.contains("powerbi-connector") -> "mongodb-odbc|powerbi-connector"
    // !APPNAME.contains("powerbi-connector") -> "mongodb-odbc"
    // this will materialize in telemetry as "mongo-rust-driver|mongodb-odbc|powerbi-connector"
    fn handle_driver_info(&self, app_name: &'_ str) -> DriverInfo {
        let driver_info = DriverInfo::builder();
        let driver_name = if app_name.contains(POWERBI_CONNECTOR) {
            format!("{DRIVER_SHORT_NAME}|{POWERBI_CONNECTOR}")
        } else {
            DRIVER_SHORT_NAME.to_string()
        };
        driver_info.name(driver_name).build()
    }

    // handle_app_name sets the appname correctly for telemetry purposes.
    // In all instances, it will set the base appname as "mongo-odbc+<version>"
    // If the APPNAME ODBC URI parameter is set and contains "powerbi-connector",
    // it will include the APPNAME supplied, i.e. "mongodb-odbc+<version>|powerbi_connector+<version>"
    // If an appName is included in the MongoDB URI, it will append that, i.e.
    // "mongodb-odbc+<version>|powerbi_connector+<version>|<appName>"
    // or "mongodb-odbc+<version>|<appName>" if no ODBC URI APPNAME is specified but there
    // is one specified in the MongoDB URI.
    fn handle_app_name(&mut self, app_name: Option<String>) -> Option<String> {
        if let Some(ref app_name) = app_name {
            log::info!("Connecting with : {app_name}");
        }
        Some(
            vec![
                Some(DEFAULT_APP_NAME.to_string()),
                self.remove(&[APPNAME]),
                app_name,
            ]
            .into_iter()
            .flatten()
            .fold(String::new(), |acc, x| {
                if acc.is_empty() {
                    x
                } else {
                    format!("{acc}|{x}")
                }
            }),
        )
    }
}

mod unit {
    #[cfg(test)]
    mod test_username_password_detection {
        use crate::odbc_uri::ODBCUri;

        #[test]
        fn test_username_password_detection() {
            assert!(ODBCUri::contains_username_and_or_password(
                "foo:bar@localhost"
            ));
            assert!(ODBCUri::contains_username_and_or_password("foo@localhost"));
            assert!(!ODBCUri::contains_username_and_or_password(
                "localhost:27017"
            ));
            assert!(!ODBCUri::contains_username_and_or_password(
                "mongodb://localhost:27017/abc?authMechanism=SCRAM-SHA-1"
            ));
        }
    }

    #[cfg(test)]
    mod test_uri_construction {
        use crate::odbc_uri::ODBCUri;

        #[test]
        fn test_no_auth_mechanism_specified_is_unmodified() {
            let uri = "mongodb://localhost:27017";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_scram_sha1_specified() {
            let uri = "mongodb://localhost:27017/abc?authMechanism=SCRAM-SHA-1";
            let expected = "mongodb://dummy_username:dummy_password@localhost:27017/abc?authMechanism=SCRAM-SHA-1";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), expected);
        }

        #[test]
        fn test_scram_sha1_specified_with_username_in_uri_is_unmodified() {
            let uri = "mongodb://foo:@localhost:27017/abc?authMechanism=SCRAM-SHA-1";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_scram_sha1_specified_with_username_and_password_in_uri_is_unmodified() {
            let uri = "mongodb://foo:bar@localhost:27017/abc?authMechanism=SCRAM-SHA-1";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_scram_sha_256_specified() {
            let uri = "mongodb://localhost:27017/abc?authMechanism=SCRAM-SHA-256";
            let expected = "mongodb://dummy_username:dummy_password@localhost:27017/abc?authMechanism=SCRAM-SHA-256";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar;")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), expected);
        }

        #[test]
        fn test_scram_sha_256_specified_with_username_in_uri_is_unmodified() {
            let uri = "mongodb://foo:@localhost:27017/abc?authMechanism=SCRAM-SHA-256";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_scram_sha_256_specified_with_username_and_password_in_uri_is_unmodified() {
            let uri = "mongodb://foo:bar@localhost:27017/abc?authMechanism=SCRAM-SHA-256";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_plain_specified() {
            let uri = "mongodb://localhost:27017/abc?authSource=$external&authMechanism=PLAIN";
            let expected = "mongodb://dummy_username:dummy_password@localhost:27017/abc?authSource=$external&authMechanism=PLAIN";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), expected);
        }

        #[test]
        fn test_plain_specified_with_username_in_uri_is_unmodified() {
            let uri = "mongodb://foo:@localhost:27017/abc?authMechanism=PLAIN";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_plain_specified_with_username_and_password_in_uri_is_unmodified() {
            let uri = "mongodb://foo:bar@localhost:27017/abc?authMechanism=PLAIN";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_mechanism_not_recognized_is_unmodified() {
            let uri = "mongodb://localhost:27017/abc?authMechanism=SCRAM-SHA-512";
            let expected = "mongodb://localhost:27017/abc?authMechanism=SCRAM-SHA-512";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), expected);
        }

        #[test]
        fn test_x509_does_not_modify_uri() {
            let uri =
                "mongodb://localhost:27017/abc?authSource=$external&authMechanism=MONGODB-X509";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_aws_does_not_modify_uri() {
            let uri =
                "mongodb://localhost:27017/abc?authSource=$external&authMechanism=MONGODB-AWS";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }

        #[test]
        fn test_gssapi_does_not_modify_uri() {
            let uri = "mongodb://alice@CORP.EXAMPLE.COM:s3cr3t@mongo.corp.example.com/?authMechanism=GSSAPI&authSource=$external";
            let mut odbc_uri = ODBCUri::new(format!("URI={uri};User=foo;PWD=bar;")).unwrap();
            assert_eq!(odbc_uri.construct_uri_for_parsing(uri).unwrap(), uri);
        }
    }

    #[cfg(test)]
    mod get_next_attribute {
        use crate::odbc_uri::ODBCUri;

        #[test]
        fn get_unbraced() {
            assert_eq!(
                ("driver".to_string(), "foo".to_string(), None),
                ODBCUri::get_next_attribute("DRIVER=foo".to_string())
                    .unwrap()
                    .unwrap(),
            );
        }

        #[test]
        fn get_braced() {
            assert_eq!(
                ("driver".to_string(), "fo[]=o".to_string(), None),
                ODBCUri::get_next_attribute("DRIVER={fo[]=o}".to_string())
                    .unwrap()
                    .unwrap(),
            );
        }

        #[test]
        fn get_unbraced_with_rest() {
            assert_eq!(
                (
                    "driver".to_string(),
                    "foo".to_string(),
                    Some("UID=stuff".to_string())
                ),
                ODBCUri::get_next_attribute("DRIVER=foo;UID=stuff".to_string())
                    .unwrap()
                    .unwrap(),
            );
        }

        #[test]
        fn get_braced_with_rest() {
            assert_eq!(
                (
                    "driver".to_string(),
                    "fo[]=o".to_string(),
                    Some("UID=stuff".to_string())
                ),
                ODBCUri::get_next_attribute("DRIVER={fo[]=o};UID=stuff".to_string())
                    .unwrap()
                    .unwrap(),
            );
        }

        #[test]
        fn get_with_non_keyword_in_keyword_position_is_error() {
            assert_eq!(
                "Invalid Uri: 'stuff' is not a valid URI keyword",
                format!(
                    "{}",
                    ODBCUri::get_next_attribute("stuff=stuff;".to_string()).unwrap_err()
                )
            );
        }
    }

    #[cfg(test)]
    mod handle_braced_value {
        use crate::odbc_uri::ODBCUri;

        #[test]
        fn no_closing_brace_is_error() {
            assert_eq!(
                "Invalid Uri: attribute value beginning with '{' must end with '}'",
                format!(
                    "{}",
                    ODBCUri::handle_braced_value("stuff;stuff").unwrap_err()
                )
            );
        }

        #[test]
        fn ends_with_brace() {
            assert_eq!(
                ("stuff".to_string(), None),
                ODBCUri::handle_braced_value("stuff}").unwrap()
            );
        }

        #[test]
        fn ends_with_semi() {
            assert_eq!(
                ("stuff".to_string(), None),
                ODBCUri::handle_braced_value("stuff};").unwrap()
            );
        }

        #[test]
        fn has_rest() {
            assert_eq!(
                ("stuff".to_string(), Some("DRIVER=foo".to_string())),
                ODBCUri::handle_braced_value("stuff};DRIVER=foo").unwrap()
            );
        }

        #[test]
        fn ends_with_brace_special_chars() {
            assert_eq!(
                ("stu%=[]}ff".to_string(), None),
                ODBCUri::handle_braced_value("stu%=[]}ff}").unwrap()
            );
        }

        #[test]
        fn ends_with_semi_special_chars() {
            assert_eq!(
                ("stu%=[]}ff".to_string(), None),
                ODBCUri::handle_braced_value("stu%=[]}ff};").unwrap()
            );
        }

        #[test]
        fn has_rest_special_chars() {
            assert_eq!(
                ("stu%=[]}ff".to_string(), Some("DRIVER=foo".to_string())),
                ODBCUri::handle_braced_value("stu%=[]}ff};DRIVER=foo").unwrap()
            );
        }
    }

    #[cfg(test)]
    mod handle_unbraced_value {
        use crate::odbc_uri::ODBCUri;

        #[test]
        fn ends_with_empty() {
            assert_eq!(
                ("stuff".to_string(), None),
                ODBCUri::handle_unbraced_value("stuff").unwrap()
            );
        }

        #[test]
        fn ends_with_semi() {
            assert_eq!(
                ("stuff".to_string(), None),
                ODBCUri::handle_unbraced_value("stuff;").unwrap()
            );
        }

        #[test]
        fn has_rest() {
            assert_eq!(
                ("stuff".to_string(), Some("DRIVER=foo".to_string())),
                ODBCUri::handle_unbraced_value("stuff;DRIVER=foo").unwrap()
            );
        }
    }

    #[cfg(test)]
    mod new {
        use crate::odbc_uri::ODBCUri;

        #[test]
        fn empty_uri_is_err() {
            assert!(ODBCUri::new(String::new()).is_err());
        }

        #[test]
        fn string_foo_is_err() {
            assert!(ODBCUri::new("Foo".to_string()).is_err());
        }

        #[test]
        fn missing_equals_is_err() {
            assert!(ODBCUri::new("driver=Foo;Bar".to_string()).is_err());
        }

        #[test]
        fn one_attribute_works() {
            use crate::map;
            let expected = ODBCUri(map! {"driver".to_string() => "Foo".to_string()});
            assert_eq!(expected, ODBCUri::new("Driver=Foo".to_string()).unwrap());
        }

        #[test]
        fn two_attributes_works() {
            use crate::map;
            let expected = ODBCUri(
                map! {"driver".to_string() => "Foo".to_string(), "server".to_string() => "bAr".to_string()},
            );
            assert_eq!(
                expected,
                ODBCUri::new("Driver=Foo;SERVER=bAr".to_string()).unwrap()
            );
        }

        #[test]
        fn standard_types_test() {
            use crate::map;
            let expected = ODBCUri(
                map! {"driver".to_string() => "Foo".to_string(), "simple_types_only".to_string() => "0".to_string()},
            );
            assert_eq!(
                expected,
                ODBCUri::new("Driver=Foo;simple_types_only=0".to_string()).unwrap()
            );
        }

        #[test]
        fn enable_max_string_length_test() {
            use crate::map;
            let expected = ODBCUri(
                map! {"driver".to_string() => "Foo".to_string(), "enable_max_string_length".to_string() => "1".to_string()},
            );
            assert_eq!(
                expected,
                ODBCUri::new("Driver=Foo;enable_max_string_length=1".to_string()).unwrap()
            );
        }

        #[test]
        fn repeated_attribute_selects_first() {
            use crate::map;
            let expected = ODBCUri(
                map! {"driver".to_string() => "Foo".to_string(), "server".to_string() => "bAr".to_string()},
            );
            assert_eq!(
                expected,
                ODBCUri::new("Driver=Foo;SERVER=bAr;Driver=F".to_string()).unwrap()
            );
        }

        #[test]
        fn two_attributes_with_trailing_semi_works() {
            use crate::map;
            let expected = ODBCUri(
                map! {"driver".to_string() => "Foo".to_string(), "server".to_string() => "bAr".to_string()},
            );
            assert_eq!(
                expected,
                ODBCUri::new("Driver=Foo;SERVER=bAr;".to_string()).unwrap()
            );
        }

        #[test]
        fn two_attributes_with_triple_trailing_semis_works() {
            use crate::map;
            let expected = ODBCUri(
                map! {"driver".to_string() => "Foo".to_string(), "server".to_string() => "bAr".to_string()},
            );
            assert_eq!(
                expected,
                ODBCUri::new("Driver=Foo;;;SERVER=bAr;;;".to_string()).unwrap()
            );
        }

        #[test]
        fn log_level() {
            use crate::map;
            let expected = ODBCUri(
                map! {"driver".to_string() => "foo".to_string(), "server".to_string() => "bAr".to_string(), "loglevel".to_string() => "debug".to_string()},
            );
            assert_eq!(
                expected,
                ODBCUri::new("Driver=foo;SERVER=bAr;LOGLEVEL=debug".to_string()).unwrap()
            );
        }

        // Verifies that get_attribute returns the DSN value after parsing.
        #[test]
        fn dsn_keyword_is_accessible_via_get_attribute() {
            let dsn = "DSN_Test";
            let odbc_uri = ODBCUri::process_uri(format!("DSN={dsn};UID=user")).unwrap();
            assert_eq!(odbc_uri.get_attribute(&["dsn"]), Some(&dsn.to_string()));
        }

        #[test]
        fn driver_keyword_yields_no_dsn() {
            let odbc_uri = ODBCUri::new("DRIVER=Foo;UID=user".to_string()).unwrap();
            assert_eq!(odbc_uri.get_attribute(&["dsn"]), None);
        }
    }

    #[cfg(test)]
    mod try_into_client_options {
        use crate::odbc_uri::ODBCUri;
        use mongodb::options::ClientOptions;

        async fn parse_uri(uri: &str) -> crate::err::Result<crate::odbc_uri::UserOptions> {
            ODBCUri::new(uri.to_string())
                .expect("test URI should be parseable by ODBCUri::new")
                .try_into_client_options()
                .await
        }

        macro_rules! assert_parse_ok {
            ($uri:expr) => {
                let result = parse_uri($uri).await;
                assert!(
                    result.is_ok(),
                    "Expected URI to parse successfully, got: {result:?}"
                );
            };
        }

        #[allow(unused_macros)]
        macro_rules! assert_parse_err {
            ($uri:expr) => {
                let uri = $uri;
                assert!(
                    parse_uri(uri).await.is_err(),
                    "Expected URI parsing to fail: {uri}"
                );
            };
        }

        #[tokio::test(flavor = "current_thread")]
        async fn x509_auth_does_not_throw_when_uid_pwd_not_specified_in_odbc_uri() {
            assert_parse_ok!(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://cluster.example.net/?authMechanism=MONGODB-X509\
                 &tls=true&tlsCertificateKeyFile=/path/to/client.pem;\
                 DATABASE=mydb;LOGLEVEL=DEBUG;"
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn gssapi_auth_does_not_throw_when_uid_pwd_not_specified_in_odbc_uri() {
            assert_parse_ok!(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://alice%40CORP.EXAMPLE.COM:s3cr3t@mongo.corp.example.com/\
                 ?authMechanism=GSSAPI&authSource=$external;\
                 DATABASE=mydb;LOGLEVEL=DEBUG;"
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn oidc_without_mechanism_properties_does_not_require_username() {
            // OIDC without authMechanismProperties means no ENVIRONMENT key exists,
            // so no username should be required.
            assert_parse_ok!(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://cluster.example.net/?authMechanism=MONGODB-OIDC&tls=true;\
                 DATABASE=mydb;"
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn oidc_ignores_min_pool_size() {
            let opts = parse_uri(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://cluster.example.net/?authMechanism=MONGODB-OIDC&minPoolSize=5;",
            )
            .await
            .unwrap();
            assert_eq!(None, opts.client_options.min_pool_size);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn oidc_identity_ignores_host_order_case_and_default_port() {
            let identity = |hosts: &'static str| async move {
                parse_uri(&format!(
                    "DRIVER={{MongoDB Atlas SQL ODBC Driver}};\
                     URI=mongodb://{hosts}/?authMechanism=MONGODB-OIDC;UID=u;"
                ))
                .await
                .unwrap()
                .oidc_login
            };
            let a = identity("A.example.com,b.example.com:27017").await;
            assert!(a.is_some());
            assert_eq!(a, identity("b.example.com,a.example.com:27017").await);
            assert_ne!(a, identity("a.example.com,c.example.com").await);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn non_oidc_has_no_oidc_identity() {
            let opts = parse_uri(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://cluster.example.net/;USER=user;PWD=pwd;",
            )
            .await
            .unwrap();
            assert_eq!(None, opts.oidc_login);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn non_oidc_keeps_min_pool_size() {
            let opts = parse_uri(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://cluster.example.net/?minPoolSize=5;USER=user;PWD=pwd;",
            )
            .await
            .unwrap();
            assert_eq!(Some(5), opts.client_options.min_pool_size);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn oidc_with_non_azure_environment_does_not_require_username() {
            assert_parse_ok!(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://cluster.example.net/?authMechanism=MONGODB-OIDC\
                 &authMechanismProperties=ENVIRONMENT:gcp,TOKEN_RESOURCE:my_audience&tls=true;\
                 DATABASE=mydb;"
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn oidc_with_azure_environment_and_username_succeeds() {
            assert_parse_ok!(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://cluster.example.net/?authMechanism=MONGODB-OIDC\
                 &authMechanismProperties=ENVIRONMENT:azure,TOKEN_RESOURCE:my_audience&tls=true;\
                 DATABASE=mydb;UID=myUser"
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn oidc_with_azure_environment_and_username_in_uri_succeeds() {
            assert_parse_ok!(
                "DRIVER={MongoDB Atlas SQL ODBC Driver};\
                 URI=mongodb://test_user@cluster.example.net/?authMechanism=MONGODB-OIDC\
                 &authMechanismProperties=ENVIRONMENT:azure,TOKEN_RESOURCE:my_audience&tls=true;\
                 DATABASE=mydb;"
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn missing_server_is_err() {
            assert_eq!(
                "Invalid Uri: server is required for a valid Mongo ODBC Uri",
                format!(
                    "{}",
                    ODBCUri::new("USER=foo;PWD=bar".to_string())
                        .unwrap()
                        .try_into_client_options()
                        .await
                        .unwrap_err()
                )
            );
        }
        #[tokio::test(flavor = "current_thread")]
        async fn missing_pwd_is_err() {
            assert_eq!(
                "Invalid Uri: One of [\"password\", \"pwd\"] is required for a valid Mongo ODBC Uri",
                format!(
                    "{}",
                    ODBCUri::new("USER=foo;SERVER=127.0.0.1:27017".to_string())
                        .unwrap()
                        .try_into_client_options()
                        .await
                        .unwrap_err()
                )
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn missing_user_is_err() {
            assert_eq!(
                "Invalid Uri: One of [\"uid\", \"user\"] is required for a valid Mongo ODBC Uri",
                format!(
                    "{}",
                    ODBCUri::new("PWD=bar;SERVER=127.0.0.1:27017".to_string())
                        .unwrap()
                        .try_into_client_options()
                        .await
                        .unwrap_err()
                )
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn use_pwd_server_works() {
            assert_eq!(
                ClientOptions::parse("mongodb://foo:bar@127.0.0.1:27017")
                    .await
                    .unwrap()
                    .credential
                    .unwrap()
                    .password,
                ODBCUri::new("USER=foo;PWD=bar;SERVER=127.0.0.1:27017".to_string())
                    .unwrap()
                    .try_into_client_options()
                    .await
                    .unwrap()
                    .client_options
                    .credential
                    .unwrap()
                    .password
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn uid_instead_of_user_works() {
            assert_eq!(
                ClientOptions::parse("mongodb://foo:bar@127.0.0.1:27017")
                    .await
                    .unwrap()
                    .credential
                    .unwrap()
                    .username,
                ODBCUri::new("UID=foo;PWD=bar;SERVER=127.0.0.1:27017".to_string())
                    .unwrap()
                    .try_into_client_options()
                    .await
                    .unwrap()
                    .client_options
                    .credential
                    .unwrap()
                    .username
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn password_instead_of_pwd_works() {
            assert_eq!(
                ClientOptions::parse("mongodb://foo:bar@127.0.0.1:27017")
                    .await
                    .unwrap()
                    .credential
                    .unwrap()
                    .password,
                ODBCUri::new("UID=foo;PassworD=bar;SERVER=127.0.0.1:27017".to_string())
                    .unwrap()
                    .try_into_client_options()
                    .await
                    .unwrap()
                    .client_options
                    .credential
                    .unwrap()
                    .password
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn uri_with_embedded_user_and_password_works() {
            let expected_opts = ClientOptions::parse("mongodb://foo:bar@127.0.0.1:27017")
                .await
                .unwrap();
            let expected_cred = expected_opts.credential.unwrap();
            let opts = ODBCUri::new("URI=mongodb://foo:bar@127.0.0.1:27017".to_string())
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap()
                .client_options;
            let cred = opts.credential.unwrap();
            assert_eq!(expected_cred.username, cred.username);
            assert_eq!(expected_cred.password, cred.password);
            assert_eq!(expected_opts.hosts, opts.hosts);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn uri_seperate_user_and_password_replace_embedded() {
            let expected_opts = ClientOptions::parse("mongodb://foo2:bar2@127.0.0.1:27017")
                .await
                .unwrap();
            let expected_cred = expected_opts.credential.unwrap();
            let opts = ODBCUri::new(
                "USER=foo2;PWD=bar2;URI=mongodb://foo:bar@127.0.0.1:27017".to_string(),
            )
            .unwrap()
            .try_into_client_options()
            .await
            .unwrap()
            .client_options;
            let cred = opts.credential.unwrap();
            assert_eq!(expected_cred.username, cred.username);
            assert_eq!(expected_cred.password, cred.password);
            assert_eq!(expected_opts.hosts, opts.hosts);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn uri_with_separate_user_and_password_works() {
            let expected_opts = ClientOptions::parse("mongodb://foo:bar@127.0.0.1:27017")
                .await
                .unwrap();
            let expected_cred = expected_opts.credential.unwrap();
            let opts = ODBCUri::new("USER=foo;PWD=bar;URI=mongodb://127.0.0.1:27017".to_string())
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap()
                .client_options;
            let cred = opts.credential.unwrap();
            assert_eq!(expected_cred.username, cred.username);
            assert_eq!(expected_cred.password, cred.password);
            assert_eq!(expected_opts.hosts, opts.hosts);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn uri_with_separate_password_works() {
            let expected_opts = ClientOptions::parse("mongodb://foo:bar@127.0.0.1:27017")
                .await
                .unwrap();
            let expected_cred = expected_opts.credential.unwrap();
            let opts = ODBCUri::new("PWD=bar;URI=mongodb://foo@127.0.0.1:27017".to_string())
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap()
                .client_options;
            let cred = opts.credential.unwrap();
            assert_eq!(expected_cred.username, cred.username);
            assert_eq!(expected_cred.password, cred.password);
            assert_eq!(expected_opts.hosts, opts.hosts);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn credless_uri_without_user_and_password_is_error() {
            assert_eq!(
                "Err(InvalidUriFormat(\"One of [\\\"uid\\\", \\\"user\\\"] is required for a valid Mongo ODBC Uri\"))".to_string(),
                format!(
                    "{:?}",
                    ODBCUri::new("URI=mongodb://127.0.0.1:27017".to_string())
                        .unwrap()
                        .try_into_client_options()
                        .await
                )
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn credless_uri_with_user_and_no_password_is_error() {
            assert_eq!(
                "Err(InvalidUriFormat(\"One of [\\\"password\\\", \\\"pwd\\\"] is required for a valid Mongo ODBC Uri when the authication mechanism is ScramSha256\"))".to_string(),
                format!(
                    "{:?}",
                    ODBCUri::new("URI=mongodb://foo@127.0.0.1:27017".to_string())
                        .unwrap()
                        .try_into_client_options()
                        .await
                )
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn ldap_correctness() {
            let odbc_str = "URI=mongodb://localhost/abc?authSource=$external&authMechanism=PLAIN;UID=foo;PWD=bar";
            let actual = ODBCUri::new(odbc_str.to_string())
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap()
                .client_options
                .credential
                .unwrap();
            assert_eq!(
                Some(mongodb::options::AuthMechanism::Plain),
                actual.mechanism
            );
            assert_eq!(Some("$external".to_string()), actual.source);
            assert_eq!(Some("foo".to_string()), actual.username);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn auth_source_correctness() {
            for (expected, uri) in [
                (
                    Some("authDB".to_string()),
                    "URI=mongodb://localhost/?authSource=authDB;UID=foo;PWD=bar",
                ),
                (None, "URI=mongodb://localhost/;UID=foo;PWD=bar"),
                (
                    Some("aut:hD@B".to_string()),
                    "URI=mongodb://localhost/?auTHSource=aut:hD@B;UID=foo;PWD=bar",
                ),
                (
                    Some("aut:hD@B".to_string()),
                    "URI=mongodb://localhost/?auTHSource=aut:hD@B&appName=tgg#fed;UID=foo;PWD=bar",
                ),
                (
                    Some("$external".to_string()),
                    "URI=mongodb://uid:pwd@localhost/?authSource=$external&appName=tgg#fed;UID=foo;PWD=bar",
                ),
                (
                    Some("aut:hD@B".to_string()),
                    "URI=mongodb://localhost/?appName=test&auTHSource=aut:hD@B;UID=foo;PWD=bar",
                ),
                (
                    Some("jfhbgvhj".to_string()),
                    "URI=mongodb://localhost/?ssl=true&appName='myauthSource=aut:hD@B'&authSource=jfhbgvhj;UID=f;PWD=b",
                ),
            ] {
                let actual = ODBCUri::new(uri.to_string())
                    .unwrap()
                    .try_into_client_options()
                    .await
                    .unwrap()
                    .client_options
                    .credential
                    .unwrap()
                    .source;
                assert_eq!(expected, actual, "expected {expected:?}, got {actual:?}");
            }
        }

        #[tokio::test(flavor = "current_thread")]
        async fn uri_seperate_server_replaces_embedded() {
            let expected_opts = ClientOptions::parse("mongodb://foo2:bar2@127.0.0.2:27017")
                .await
                .unwrap();
            let opts = ODBCUri::new(
                "SERVER=127.0.0.2:27017;URI=mongodb://foo:bar@127.0.0.1:27017".to_string(),
            )
            .unwrap()
            .try_into_client_options()
            .await
            .unwrap()
            .client_options;
            assert_eq!(expected_opts.hosts[0], opts.hosts[0]);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn supplied_args_override_dsn_args() {
            // we leave dsn out of the uri so that it doesn't try to query the registry in the test
            let expected_opts = ClientOptions::parse(
                "mongodb://foo:bar@www.atlas.net:27017/?authSource=authDB&ssl=true",
            )
            .await
            .unwrap();
            let expected_cred = expected_opts.credential.unwrap();
            let opts = ODBCUri::new("UID=foo;PWD=bar;SERVER=www.atlas.net:27017;User=foo2;Password=bar2;uri=mongodb://localhost:29000/?authSource=authDB&ssl=true".to_string())
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap().client_options;
            let cred = opts.credential.unwrap();
            assert_eq!(expected_opts.hosts[0], opts.hosts[0]);
            assert_eq!(expected_cred.username, cred.username);
            assert_eq!(expected_cred.password, cred.password);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn no_app_name_in_odbc_uri_or_mongodb_uri_still_shows_odbc_driver_version() {
            use constants::DEFAULT_APP_NAME;
            let uri_opts =
                ODBCUri::new("USER=foo;PWD=bar;URI=mongodb://localhost:27017/".to_string())
                    .unwrap()
                    .try_into_client_options()
                    .await
                    .unwrap();
            assert_eq!(*DEFAULT_APP_NAME, uri_opts.client_options.app_name.unwrap());
        }

        #[tokio::test(flavor = "current_thread")]
        async fn app_name_in_odbc_uri_and_no_mongodb_uri() {
            use constants::DEFAULT_APP_NAME;
            let uri_opts = ODBCUri::new(
                "USER=foo;PWD=bar;SERVER=localhost:27017;APPNAME=powerbi-connector+1.0.0"
                    .to_string(),
            )
            .unwrap()
            .try_into_client_options()
            .await
            .unwrap();
            assert_eq!(
                format!("{}|powerbi-connector+1.0.0", *DEFAULT_APP_NAME),
                uri_opts.client_options.app_name.unwrap()
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn no_app_name_in_odbc_uri_and_no_mongodb_uri() {
            use constants::DEFAULT_APP_NAME;
            let uri_opts = ODBCUri::new("USER=foo;PWD=bar;SERVER=localhost:27017;".to_string())
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap();
            assert_eq!(*DEFAULT_APP_NAME, uri_opts.client_options.app_name.unwrap());
        }

        #[tokio::test(flavor = "current_thread")]
        async fn app_name_in_odbc_uri_shows_with_odbc_driver_version_added() {
            use constants::DEFAULT_APP_NAME;
            let uri_opts = ODBCUri::new(
                "USER=foo;PWD=bar;URI=mongodb://localhost:27017/;APPNAME=powerbi-connector+1.0.0"
                    .to_string(),
            )
            .unwrap()
            .try_into_client_options()
            .await
            .unwrap();

            assert_eq!(
                format!("{}|powerbi-connector+1.0.0", *DEFAULT_APP_NAME),
                uri_opts.client_options.app_name.unwrap()
            );
        }
        #[tokio::test(flavor = "current_thread")]
        async fn app_name_in_odbc_uri_and_mongodb_uri_chains_and_adds_odbc_driver_version() {
            use constants::DEFAULT_APP_NAME;
            let uri_opts = ODBCUri::new(
                "USER=foo;PWD=bar;URI=mongodb://localhost:27017/?appName=foo;APPNAME=powerbi-connector+1.0.0"
                    .to_string(),
            )
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap();

            assert_eq!(
                format!("{}|powerbi-connector+1.0.0|foo", *DEFAULT_APP_NAME),
                uri_opts.client_options.app_name.unwrap()
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn driver_info_with_powerbi_provided() {
            use constants::DRIVER_SHORT_NAME;
            let uri_opts = ODBCUri::new(
                "USER=foo;PWD=bar;URI=mongodb://localhost:27017/?appName=foo;APPNAME=powerbi-connector+1.0.0"
                    .to_string(),
            )
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap();

            assert_eq!(
                format!("{DRIVER_SHORT_NAME}|powerbi-connector",),
                uri_opts.client_options.driver_info.unwrap().name
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn driver_info_with_no_powerbi_provided() {
            use constants::DRIVER_SHORT_NAME;
            let uri_opts = ODBCUri::new(
                "USER=foo;PWD=bar;URI=mongodb://localhost:27017/?appName=foo;".to_string(),
            )
            .unwrap()
            .try_into_client_options()
            .await
            .unwrap();

            assert_eq!(
                DRIVER_SHORT_NAME,
                uri_opts.client_options.driver_info.unwrap().name
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn driver_info_with_no_mongodb_uri_and_no_odbc_uri_appname() {
            use constants::DRIVER_SHORT_NAME;
            let uri_opts = ODBCUri::new("USER=foo;PWD=bar;SERVER=localhost:27017".to_string())
                .unwrap()
                .try_into_client_options()
                .await
                .unwrap();

            assert_eq!(
                DRIVER_SHORT_NAME,
                uri_opts.client_options.driver_info.unwrap().name
            );
        }
    }
}
