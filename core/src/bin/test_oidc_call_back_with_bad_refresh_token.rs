use mongo_odbc_core::{oidc_auth::*, test_config::*};
use mongodb::options::oidc::{CallbackContext, IdpServerInfo};

// This shows that oidc_call_back falls back to the browser when the refresh token is bad: the
// refresh fails, and the web browser opens to log in again.
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let c = CallbackContext::builder()
        .idp_info(
            IdpServerInfo::builder()
                .issuer(ISSUER_URL.to_string())
                .client_id(Some(CLIENT_ID.to_string()))
                .request_scopes(Some(vec!["openid".to_string()]))
                .build(),
        )
        .refresh_token(Some(BAD_REFRESH_TOKEN.to_string()))
        .version(1u32)
        .build();
    // this should return something similar to: Some(Other("OpenID Connect: code exchange failed:
    // Server returned error response: StandardErrorResponse { error: invalid_grant,
    // error_description: Some(\"The refresh token is invalid or expired.\"), error_uri: None }"))
    println!(
        "Refreshing alone fails: {:?}",
        do_refresh(c.clone()).await.unwrap_err()
    );
    println!(
        "The callback logs in through the browser instead: {:?}",
        oidc_call_back(c).await.unwrap()
    );
}
