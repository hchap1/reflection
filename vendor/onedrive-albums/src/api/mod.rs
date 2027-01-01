use reqwest::Client;
use serde::de::DeserializeOwned;

use crate::error::Res;

pub mod download;
pub mod albums;
pub mod photos;
pub mod drive;

#[derive(Clone, Debug)]
pub enum OnedriveError {
    BadStatus,
    MissingImageMetadata,

    /// A request the API refused: the HTTP status and the start of its reply
    Refused(u16, String)
}

/// The error for a refused response, keeping the status and enough of the
/// reply to say why
pub(crate) async fn refused(res: reqwest::Response) -> OnedriveError {
    let status = res.status().as_u16();
    let mut body = res.text().await.unwrap_or_default();
    body.truncate(300);
    OnedriveError::Refused(status, body)
}

pub async fn make_request<T: DeserializeOwned>(url: &str, access_token: String, parameters: Vec<(String, String)>) -> Res<T> {
    let client = Client::new();
    let res = client.get(url)
        .bearer_auth(access_token.as_str())
        .form(&parameters)
        .send()
        .await?;

    // If the status indicates failure, don't bother with serde.
    if !res.status().is_success() {
        println!("{}", res.text().await?);
        return Err(OnedriveError::BadStatus.into());
    }

    // Extract body of response.
    let body = res.text().await?;

    // Attempt to deserialize with T.
    let object: T = serde_json::from_str(body.as_str())?;
    Ok(object)
}
