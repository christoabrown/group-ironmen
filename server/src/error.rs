use actix_web::{http::StatusCode, HttpResponse, ResponseError};
use deadpool_postgres::PoolError;
use derive_more::{Display, From};

/// `Display` is the full error, as logged; [`ApiError::client_body`] is what
/// the client is told.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Display, From)]
pub enum ApiError {
    #[display("PoolError: {_0}")]
    PoolError(PoolError),
    #[display("PGError: {_0}")]
    PGError(tokio_postgres::error::Error),
    #[display("SerdeJsonError: {_0}")]
    SerdeJsonError(serde_json::Error),
    #[from(ignore)]
    #[display("GroupCreationError: {_0}")]
    GroupCreationError(tokio_postgres::error::Error),
    #[from(ignore)]
    #[display("UpdateGroupMemberError: {_0}")]
    UpdateGroupMemberError(tokio_postgres::error::Error),
    #[from(ignore)]
    #[display("GetGroupError: {_0}")]
    GetGroupError(tokio_postgres::error::Error),
    #[from(ignore)]
    #[display("AddMemberError: {_0}")]
    AddMemberError(tokio_postgres::error::Error),
    #[from(ignore)]
    #[display("GetGroupDataError: {_0}")]
    GetGroupDataError(tokio_postgres::error::Error),
    #[from(ignore)]
    #[display("DeleteGroupMemberError: {_0}")]
    DeleteGroupMemberError(tokio_postgres::error::Error),
    #[from(ignore)]
    #[display("RenameGroupMemberError: {_0}")]
    RenameGroupMemberError(tokio_postgres::error::Error),
    #[from(ignore)]
    #[display("IsMemberInGroupError: {_0}")]
    IsMemberInGroupError(tokio_postgres::error::Error),
    #[from(ignore)]
    #[display("GetSkillsDataError: {_0}")]
    GetSkillsDataError(tokio_postgres::error::Error),
    #[display("Group has already reached the maximum amount of players")]
    GroupFullError,
    /// No group matches the given name and token.
    #[display("Group not found")]
    GroupNotFound,
    /// No member of the group has the given name.
    #[display("Member not found")]
    MemberNotFound,
    #[display("UreqError: {_0}")]
    UreqError(ureq::Error),
    #[display("{_0}")]
    GroupMemberValidationError(String),
}
impl std::error::Error for ApiError {}

impl ApiError {
    /// The response body. Database errors and unknown groups get an empty
    /// body: their details stay in the server log.
    fn client_body(&self) -> String {
        match self {
            ApiError::PoolError(_)
            | ApiError::SerdeJsonError(_)
            | ApiError::UreqError(_)
            | ApiError::GroupFullError
            | ApiError::MemberNotFound
            | ApiError::GroupMemberValidationError(_) => self.to_string(),
            _ => String::new(),
        }
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        match self {
            ApiError::GroupNotFound => StatusCode::UNAUTHORIZED,
            ApiError::MemberNotFound => StatusCode::NOT_FOUND,
            ApiError::GroupFullError | ApiError::GroupMemberValidationError(_) => {
                StatusCode::BAD_REQUEST
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let status = self.status_code();
        // A rejection of client input (4xx) is not a service failure, so it
        // is not logged at error level (which would also mark the span).
        if status.is_server_error() {
            tracing::error!(error = %self, "request failed");
        } else {
            tracing::debug!(error = %self, "request rejected");
        }
        HttpResponse::build(status).body(self.client_body())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::body::MessageBody;

    fn response(err: ApiError) -> (StatusCode, String) {
        let res = err.error_response();
        let status = res.status();
        let body = res.into_body().try_into_bytes().unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[test]
    fn responses_keep_their_status_and_body() {
        assert_eq!(
            response(ApiError::GroupNotFound),
            (StatusCode::UNAUTHORIZED, String::new())
        );
        assert_eq!(
            response(ApiError::MemberNotFound),
            (StatusCode::NOT_FOUND, "Member not found".to_owned())
        );
        assert_eq!(
            response(ApiError::GroupFullError),
            (
                StatusCode::BAD_REQUEST,
                "Group has already reached the maximum amount of players".to_owned()
            )
        );
        assert_eq!(
            response(ApiError::GroupMemberValidationError("bad name".to_owned())),
            (StatusCode::BAD_REQUEST, "bad name".to_owned())
        );
        let json_err = serde_json::from_str::<u8>("x").unwrap_err();
        let expected = format!("SerdeJsonError: {json_err}");
        assert_eq!(
            response(ApiError::SerdeJsonError(json_err)),
            (StatusCode::INTERNAL_SERVER_ERROR, expected)
        );
    }
}
