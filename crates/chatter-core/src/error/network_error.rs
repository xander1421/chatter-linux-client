//! Network-specific errors.
//!
//! Errors related to network operations with gRPC status mapping.

use std::error::Error as StdError;
use thiserror::Error;
use tonic::{Code, Status};

// h3's StreamError does not expose the nested connection error via source().
#[cfg(feature = "quic")]
pub(crate) fn is_h3_timeout(error: &(dyn StdError + 'static)) -> bool {
    use h3::error::{ConnectionError, StreamError};
    use h3::quic::ConnectionErrorIncoming;

    let connection = match error.downcast_ref::<StreamError>() {
        Some(StreamError::ConnectionError(inner)) => Some(inner),
        _ => error.downcast_ref::<ConnectionError>(),
    };
    matches!(
        connection,
        Some(ConnectionError::Timeout | ConnectionError::Remote(ConnectionErrorIncoming::Timeout))
    ) || matches!(
        error.downcast_ref::<quinn::ConnectionError>(),
        Some(quinn::ConnectionError::TimedOut)
    )
}

/// Network error with gRPC status code classification.
#[derive(Debug, Clone, Error)]
pub enum NetworkError {
    /// The connection or tonic readiness check failed before the request was sent.
    #[error("request not sent: {0}")]
    RequestNotSent(String),
    /// Connection to server failed.
    #[error("connection failed: {0}")]
    ConnectionFailed(String),

    /// Request timed out.
    #[error("request timeout")]
    Timeout,

    /// Server is unavailable (temporary).
    #[error("server unavailable")]
    Unavailable,

    /// The local pre-fetched pool is below the amount available for this send.
    #[error("waiting for anonymous credentials")]
    AnonymousCredentialsUnavailable,

    /// The request or stream used a handle from before a route switch.
    #[error("transport changed")]
    TransportChanged,

    /// Shield cannot start while a call still holds its direct media lease.
    #[error("an active call has not authorized direct media in Shield")]
    ShieldBlockedByActiveCall,

    /// Authentication required or invalid.
    #[error("authentication required")]
    Unauthenticated,

    /// Permission denied for operation.
    #[error("permission denied")]
    PermissionDenied,

    /// The SVR PIN check failed. Older servers omit its remaining budget.
    #[error("wrong backup PIN")]
    SvrWrongPin { remaining_attempts: Option<u32> },

    /// Requested resource not found.
    #[error("resource not found: {0}")]
    NotFound(String),

    /// Invalid request data.
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// Rate limited by server.
    #[error("rate limited")]
    RateLimited,

    /// Mailbox issuance answered with its daily quota refusal.
    #[error("daily mailbox token quota exhausted")]
    MailboxQuotaExceeded,

    /// Server-side error.
    #[error("server error: {0}")]
    ServerError(String),

    /// Permanent data loss reported by server.
    #[error("data loss: {0}")]
    DataLoss(String),

    /// A sealed send named a device set that is not the recipient's
    /// registered devices (`SendSealedMessageResponse.mismatched_devices`,
    /// Signal-Server's 409 / 410). Nothing was queued.
    #[error("recipient devices changed: missing {missing:?}, extra {extra:?}, stale {stale:?}")]
    MismatchedDevices {
        missing: Vec<u32>,
        extra: Vec<u32>,
        stale: Vec<u32>,
    },

    /// A secret-chat (anonymous DM / anonymous group) operation has no Tor
    /// route: the build lacks the `onion` feature, or no server `.onion` is
    /// pinned. Secret-chat traffic never falls back to the direct transport.
    #[error("secret chats need Tor (onion): {0}")]
    SecretChatNeedsTor(&'static str),

    /// No sealed-sender access to the recipient: the server rejected our
    /// UAK (stale profile key), or there is none and this send must not go
    /// identified (receipts, typing, Shield). Nothing was queued; the send
    /// never falls back to Basic auth.
    #[error("no sealed-sender access to the recipient")]
    SealedAccessUnavailable,

    /// Unknown or unclassified error.
    #[error("unknown error: {0}")]
    Unknown(String),
}

impl NetworkError {
    /// Convert a tonic Status to NetworkError.
    ///
    /// Maps gRPC status codes to appropriate error variants.
    pub fn from_status(status: &Status) -> Self {
        let message = status.message().to_string();
        let code = status.code();

        // tonic's readiness check precedes the RPC call. Its connect error
        // cannot have delivered any request bytes, unlike an h2 error after
        // the call starts. A bare Unavailable remains ambiguous.
        let mut source = StdError::source(status);
        let mut connect_error = false;
        while let Some(error) = source {
            if matches!(error.downcast_ref::<Self>(), Some(Self::TransportChanged)) {
                return Self::TransportChanged;
            }
            if error.is::<tonic::ConnectError>() || format!("{error:?}").contains("ConnectError") {
                connect_error = true;
                break;
            }
            // A live H3 stream may time out after submission. Keep the
            // retained envelope for replay without claiming it never left.
            #[cfg(feature = "quic")]
            if code == Code::Unknown && is_h3_timeout(error) {
                return Self::Timeout;
            }
            source = error.source();
        }
        if message.starts_with("Service was not ready:") || connect_error {
            return Self::RequestNotSent(message);
        }

        // Log detailed error info for debugging
        tracing::debug!(
            code = ?code,
            message = %message,
            metadata = ?status.metadata(),
            "gRPC error status"
        );

        // Check for h2/http2 errors in the message (these come from transport layer)
        if message.contains("h2 protocol error") || message.contains("http2 error") {
            tracing::warn!(
                code = ?code,
                message = %message,
                source = ?StdError::source(status),
                "HTTP/2 protocol error detected - this may be a transport issue"
            );
        }

        match code {
            Code::Ok => NetworkError::Unknown("unexpected OK status as error".to_string()),
            Code::Cancelled => NetworkError::Unknown(format!("cancelled: {}", message)),
            Code::Unknown => {
                // "Service was not ready: transport error" comes from tonic's .ready()
                // check when the HTTP/2 connection is temporarily down. Treat as Unavailable
                // so retry logic can recover.
                if message.contains("transport error") || message.contains("Service was not ready")
                {
                    tracing::warn!(
                        message = %message,
                        "Transport-level error detected in Code::Unknown — treating as Unavailable"
                    );
                    NetworkError::Unavailable
                } else {
                    NetworkError::Unknown(message)
                }
            }
            Code::InvalidArgument => NetworkError::InvalidRequest(message),
            Code::DeadlineExceeded => NetworkError::Timeout,
            Code::NotFound => NetworkError::NotFound(message),
            Code::AlreadyExists => {
                NetworkError::InvalidRequest(format!("already exists: {}", message))
            }
            Code::PermissionDenied => NetworkError::PermissionDenied,
            Code::ResourceExhausted => NetworkError::RateLimited,
            Code::FailedPrecondition => {
                NetworkError::InvalidRequest(format!("precondition failed: {}", message))
            }
            Code::Aborted => NetworkError::ServerError(format!("aborted: {}", message)),
            Code::OutOfRange => NetworkError::InvalidRequest(format!("out of range: {}", message)),
            Code::Unimplemented => NetworkError::ServerError(format!("unimplemented: {}", message)),
            Code::Internal => NetworkError::ServerError(message),
            Code::Unavailable => {
                // NetworkError::Unavailable is a unit variant, so everything the
                // transport had to say is dropped here. That is why OPEN-ITEMS
                // §73 could only report "Unavailable in 0.00s, server logs
                // nothing" after eliminating six hypotheses: the answer was in
                // this `message` and in `status`'s source chain, and neither ever
                // reached a log. Say it before discarding it.
                tracing::warn!(
                    message = %message,
                    source = ?StdError::source(status),
                    metadata = ?status.metadata(),
                    "gRPC UNAVAILABLE — the transport's own reason, which the \
                     NetworkError variant cannot carry"
                );
                NetworkError::Unavailable
            }
            Code::DataLoss => NetworkError::DataLoss(message),
            Code::Unauthenticated => NetworkError::Unauthenticated,
        }
    }

    /// Returns true if this error is potentially retryable.
    ///
    /// Retryable errors include:
    /// - `Unavailable` - Server temporarily down
    /// - `RateLimited` - Can retry after backoff
    /// - `ServerError` - Transient server issues
    /// - `Timeout` - Network or server slow
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            NetworkError::RequestNotSent(_)
                | NetworkError::Unavailable
                | NetworkError::AnonymousCredentialsUnavailable
                | NetworkError::TransportChanged
                | NetworkError::RateLimited
                | NetworkError::MailboxQuotaExceeded
                | NetworkError::ServerError(_)
                | NetworkError::Timeout
        )
    }

    /// No byte of the request left the device: the connection or readiness
    /// check failed first, or a secret-chat send found no Tor route.
    pub fn is_provably_unsent(&self) -> bool {
        matches!(
            self,
            NetworkError::RequestNotSent(_) | NetworkError::SecretChatNeedsTor(_)
        )
    }

    /// The server answered and refused the request, so nothing it carried
    /// was accepted. Transport failures, timeouts and server-side errors are
    /// not definite: the server may have processed the request anyway.
    pub fn is_definite_rejection(&self) -> bool {
        matches!(
            self,
            NetworkError::InvalidRequest(_)
                | NetworkError::PermissionDenied
                | NetworkError::SvrWrongPin { .. }
                | NetworkError::Unauthenticated
                | NetworkError::NotFound(_)
                | NetworkError::RateLimited
                | NetworkError::MailboxQuotaExceeded
                | NetworkError::MismatchedDevices { .. }
        )
    }

    /// Returns true if this error indicates a transport/connection failure.
    ///
    /// Transport errors mean the HTTP/2 connection is stale or broken.
    /// Callers should reconnect the pool before retrying.
    pub fn is_transport_error(&self) -> bool {
        matches!(
            self,
            NetworkError::RequestNotSent(_)
                | NetworkError::Unavailable
                | NetworkError::ConnectionFailed(_)
        )
    }

    /// Returns true if this is an authentication-related error.
    ///
    /// Auth errors include:
    /// - `Unauthenticated` - No valid credentials
    /// - `PermissionDenied` - Valid credentials but insufficient permissions
    pub fn is_auth_error(&self) -> bool {
        matches!(
            self,
            NetworkError::Unauthenticated
                | NetworkError::PermissionDenied
                | NetworkError::SvrWrongPin { .. }
        )
    }

    /// The server refuses this caller the resource (`PermissionDenied`) or
    /// says it is gone (`NotFound`): retrying the same request cannot help.
    pub fn is_access_refused(&self) -> bool {
        matches!(
            self,
            NetworkError::PermissionDenied
                | NetworkError::SvrWrongPin { .. }
                | NetworkError::NotFound(_)
        )
    }

    /// The server refused a sealed send because a device it names is not
    /// registered (retired by Log Out / unlink): `MismatchedDevices` with
    /// `extra` devices. The sender should stop encrypting to those devices.
    pub fn is_unknown_destination_device(&self) -> bool {
        matches!(self, NetworkError::MismatchedDevices { extra, .. } if !extra.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The refusal `chatter_proto::codec` returns for a response that fails
    /// declared validation (see its tests) is terminal and possibly applied.
    #[test]
    fn response_validation_refusal_is_data_loss() {
        use chatter_proto::{
            codec::ResponseValidationError, protovalidate::ContentValidationError,
        };
        let mut status = Status::data_loss("RPC response failed declared validation");
        status.set_source(std::sync::Arc::new(ResponseValidationError(
            ContentValidationError::Decode("invalid protobuf".into()),
        )));
        let network = NetworkError::from_status(&status);
        assert!(matches!(network, NetworkError::DataLoss(_)));
        assert!(!network.is_retryable());
        assert!(!network.is_transport_error());
        // The server may already have accepted a mutating request.
        assert!(!network.is_definite_rejection());
    }

    /// A channel the server refuses us (left, removed, deleted, or never
    /// authorized) is skipped by the syncs instead of failing every cycle.
    #[test]
    fn refused_channel_access_is_not_retried() {
        for status in [
            Status::permission_denied("no permission to read channel messages"),
            Status::not_found("channel not found"),
        ] {
            let err = NetworkError::from_status(&status);
            assert!(err.is_access_refused(), "{err}");
            assert!(!err.is_retryable(), "{err}");
        }
        assert!(!NetworkError::from_status(&Status::internal("x")).is_access_refused());
    }

    #[test]
    fn test_from_status_unavailable() {
        let status = Status::unavailable("server down");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::Unavailable));
        assert!(err.is_retryable());
    }

    #[test]
    fn test_from_status_unauthenticated() {
        let status = Status::unauthenticated("invalid token");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::Unauthenticated));
        assert!(err.is_auth_error());
        assert!(!err.is_retryable());
    }

    #[test]
    fn test_from_status_permission_denied() {
        let status = Status::permission_denied("access denied");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::PermissionDenied));
        assert!(err.is_auth_error());
    }

    #[test]
    fn test_from_status_not_found() {
        let status = Status::not_found("user not found");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::NotFound(_)));
        assert!(!err.is_retryable());
    }

    #[test]
    fn test_from_status_deadline_exceeded() {
        let status = Status::deadline_exceeded("request timed out");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::Timeout));
        assert!(err.is_retryable());
    }

    #[test]
    fn test_from_status_resource_exhausted() {
        let status = Status::resource_exhausted("rate limit exceeded");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::RateLimited));
        assert!(err.is_retryable());
    }

    #[test]
    fn test_from_status_internal() {
        let status = Status::internal("internal error");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::ServerError(_)));
        assert!(err.is_retryable());
    }

    #[test]
    fn test_from_status_invalid_argument() {
        let status = Status::invalid_argument("bad input");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::InvalidRequest(_)));
        assert!(!err.is_retryable());
    }

    #[test]
    fn test_from_status_unknown_transport_error_is_retryable() {
        // "Service was not ready: transport error" from tonic .ready() check:
        // no request bytes left, so it is the provably-unsent variant.
        let status = Status::new(Code::Unknown, "Service was not ready: transport error");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::RequestNotSent(_)));
        assert!(err.is_retryable());
    }

    #[test]
    fn test_from_status_unknown_generic_not_retryable() {
        let status = Status::new(Code::Unknown, "something else went wrong");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::Unknown(_)));
        assert!(!err.is_retryable());
    }

    #[test]
    fn test_from_status_data_loss() {
        let status = Status::new(Code::DataLoss, "backup destroyed");
        let err = NetworkError::from_status(&status);
        assert!(matches!(err, NetworkError::DataLoss(_)));
        assert!(!err.is_retryable());
        assert!(!err.is_transport_error());
    }

    #[test]
    fn test_is_transport_error() {
        assert!(NetworkError::Unavailable.is_transport_error());
        assert!(NetworkError::ConnectionFailed("stale".into()).is_transport_error());
        // Retryable but not transport-specific:
        assert!(!NetworkError::RateLimited.is_transport_error());
        assert!(!NetworkError::ServerError("boom".into()).is_transport_error());
        assert!(!NetworkError::Timeout.is_transport_error());
        // Non-retryable:
        assert!(!NetworkError::NotFound("x".into()).is_transport_error());
    }

    #[test]
    fn test_error_display() {
        let err = NetworkError::ConnectionFailed("host unreachable".to_string());
        assert_eq!(err.to_string(), "connection failed: host unreachable");

        let err = NetworkError::Timeout;
        assert_eq!(err.to_string(), "request timeout");

        let err = NetworkError::NotFound("channel-123".to_string());
        assert_eq!(err.to_string(), "resource not found: channel-123");
    }

    #[test]
    fn test_unknown_destination_device() {
        let extra = NetworkError::MismatchedDevices {
            missing: vec![],
            extra: vec![3],
            stale: vec![],
        };
        assert!(extra.is_unknown_destination_device());
        let missing = NetworkError::MismatchedDevices {
            missing: vec![3],
            extra: vec![],
            stale: vec![],
        };
        assert!(!missing.is_unknown_destination_device());
        let err =
            NetworkError::from_status(&Status::failed_precondition("unknown destination device"));
        assert!(
            !err.is_unknown_destination_device(),
            "the server no longer answers with a status"
        );
    }
}
