//! File gRPC client.
//!
//! Client for Signal-style encrypted attachments: presigned upload/download
//! URLs. Bytes go directly to RustFS; the server only brokers URLs.

use std::sync::Arc;

use crate::mailbox::token_manager::TokenManager;
use crate::network::grpc::transport::GrpcTransport;
use tonic::service::interceptor::InterceptedService;

use crate::error::NetworkError;
use crate::network::grpc::interceptors::AuthInterceptor;
use chatter_proto::chat_v1::{
    AbortAttachmentMultipartUploadRequest, CompleteAttachmentMultipartUploadRequest,
    ConfirmAttachmentUploadRequest, ConfirmAttachmentUploadResponse,
    CreateAttachmentMultipartUploadRequest, CreateAttachmentMultipartUploadResponse,
    GetAttachmentDownloadUrlRequest, GetAttachmentDownloadUrlResponse,
    GetAttachmentUploadUrlRequest, GetAttachmentUploadUrlResponse,
    file_service_client::FileServiceClient,
};

/// File service client wrapper.
///
/// Wraps the generated FileServiceClient with ergonomic APIs and error mapping.
pub struct FileClient {
    inner: FileServiceClient<InterceptedService<GrpcTransport, AuthInterceptor>>,
    private_tokens: Option<Arc<TokenManager>>,
}

impl FileClient {
    /// Create a new FileClient from pool components.
    pub fn new(channel: GrpcTransport, interceptor: AuthInterceptor) -> Self {
        Self {
            inner: FileServiceClient::with_interceptor(channel, interceptor),
            private_tokens: None,
        }
    }

    pub(super) fn private_channel(channel: GrpcTransport, tokens: Arc<TokenManager>) -> Self {
        let mut client = Self::new(channel, AuthInterceptor::new());
        client.private_tokens = Some(tokens);
        client
    }

    fn mint_request<T>(&self, payload: T) -> Result<tonic::Request<T>, NetworkError> {
        let mut request = tonic::Request::new(payload);
        if let Some(tokens) = &self.private_tokens {
            let token = tokens.claim_send_credential()?;
            super::interceptors::insert_blind_credential(
                &mut request,
                &token.public_key,
                &token.signature,
            )
            .map_err(|status| NetworkError::from_status(&status))?;
        }
        Ok(request)
    }

    // ==================== Attachment URL RPCs ====================

    /// Get a presigned upload URL for an attachment.
    ///
    /// # Arguments
    ///
    /// * `encrypted_size` - Size of the encrypted attachment in bytes
    pub async fn get_attachment_upload_url(
        &mut self,
        encrypted_size: u64,
    ) -> Result<GetAttachmentUploadUrlResponse, NetworkError> {
        let request = GetAttachmentUploadUrlRequest { encrypted_size };

        let request = self.mint_request(request)?;
        let response = if self.private_tokens.is_some() {
            self.inner.get_private_attachment_upload_url(request).await
        } else {
            self.inner.get_attachment_upload_url(request).await
        };
        response
            .map(|r| r.into_inner())
            .map_err(|s| NetworkError::from_status(&s))
    }

    /// Confirm an attachment upload completed.
    ///
    /// # Arguments
    ///
    /// * `cdn_key` - The CDN key from the upload URL response
    pub async fn confirm_attachment_upload(
        &mut self,
        cdn_key: &str,
    ) -> Result<ConfirmAttachmentUploadResponse, NetworkError> {
        let inner = self.inner.clone();
        confirm_with_retry(cdn_key, move |request| {
            let mut inner = inner.clone();
            async move {
                inner
                    .confirm_attachment_upload(request)
                    .await
                    .map(|r| r.into_inner())
            }
        })
        .await
        .map_err(|status| NetworkError::from_status(&status))
    }

    /// Get a presigned download URL for an attachment.
    ///
    /// # Arguments
    ///
    /// * `cdn_key` - The CDN key of the attachment to download
    pub async fn get_attachment_download_url(
        &mut self,
        cdn_key: &str,
    ) -> Result<GetAttachmentDownloadUrlResponse, NetworkError> {
        // A private capability never goes onto a connection carrying account credentials.
        if self.private_tokens.is_none() && cdn_key.len() == 25 && cdn_key.starts_with("pa_") {
            return Err(NetworkError::Unavailable);
        }
        let request = GetAttachmentDownloadUrlRequest {
            cdn_key: cdn_key.to_string(),
        };

        let request = self.mint_request(request)?;
        let response = if self.private_tokens.is_some() {
            self.inner
                .get_private_attachment_download_url(request)
                .await
        } else {
            self.inner.get_attachment_download_url(request).await
        };
        response
            .map(|r| r.into_inner())
            .map_err(|s| NetworkError::from_status(&s))
    }

    // ==================== Multipart Upload RPCs ====================

    /// Start a multipart upload; returns upload_id + presigned part URLs.
    pub async fn create_attachment_multipart_upload(
        &mut self,
        encrypted_size: u64,
    ) -> Result<CreateAttachmentMultipartUploadResponse, NetworkError> {
        let request = CreateAttachmentMultipartUploadRequest { encrypted_size };
        let request = self.mint_request(request)?;
        let response = if self.private_tokens.is_some() {
            self.inner
                .create_private_attachment_multipart_upload(request)
                .await
        } else {
            self.inner.create_attachment_multipart_upload(request).await
        };
        response
            .map(|r| r.into_inner())
            .map_err(|s| NetworkError::from_status(&s))
    }

    /// Finalize a multipart upload with the collected part ETags.
    ///
    /// Retries transient `Unavailable` / `DeadlineExceeded` statuses with
    /// bounded exponential backoff against the same `(cdn_key, upload_id, parts)`
    /// because multipart completion is idempotent.
    pub async fn complete_attachment_multipart_upload(
        &mut self,
        cdn_key: &str,
        upload_id: &str,
        parts: Vec<chatter_proto::chat_v1::CompletedPart>,
    ) -> Result<(), NetworkError> {
        let inner = self.inner.clone();
        complete_multipart_with_retry(cdn_key, upload_id, parts, move |request| {
            let mut inner = inner.clone();
            async move {
                inner
                    .complete_attachment_multipart_upload(request)
                    .await
                    .map(|_| ())
            }
        })
        .await
        .map_err(|s| NetworkError::from_status(&s))
    }

    /// Abort a multipart upload (best-effort cleanup on client give-up).
    pub async fn abort_attachment_multipart_upload(
        &mut self,
        cdn_key: &str,
        upload_id: &str,
    ) -> Result<(), NetworkError> {
        let request = AbortAttachmentMultipartUploadRequest {
            cdn_key: cdn_key.to_string(),
            upload_id: upload_id.to_string(),
        };
        self.inner
            .abort_attachment_multipart_upload(request)
            .await
            .map(|_| ())
            .map_err(|s| NetworkError::from_status(&s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Note: Full integration tests require a running server.
    // These tests verify compilation and basic structure.

    #[test]
    fn test_file_client_construction_types() {
        // This test verifies the type signatures compile correctly.
        // We can't actually create a client without a real channel,
        // but we verify the wrapper pattern is correct.
        fn _verify_types(channel: GrpcTransport, interceptor: AuthInterceptor) {
            let _client = FileClient::new(channel, interceptor);
        }
    }

    #[test]
    fn test_get_attachment_upload_url_request_construction() {
        // Verify GetAttachmentUploadUrlRequest struct can be constructed
        let request = GetAttachmentUploadUrlRequest {
            encrypted_size: 2048,
        };
        assert_eq!(request.encrypted_size, 2048);
    }

    #[test]
    fn test_create_multipart_request_construction() {
        let request = CreateAttachmentMultipartUploadRequest {
            encrypted_size: 200 * 1024 * 1024,
        };
        assert_eq!(request.encrypted_size, 200 * 1024 * 1024);
    }
}

// The server may retain an uncertain immutable promotion for its five-minute
// lease. The public error filter hides response text, so retry transient statuses:
// never create a new upload, key, destination or message from this loop.
async fn retry_idempotent_finalize<T, F, Fut>(
    timeout_message: &'static str,
    mut call: F,
) -> Result<T, tonic::Status>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, tonic::Status>>,
{
    use std::time::Duration;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(330);
    let mut delay = Duration::from_millis(250);
    loop {
        let result = tokio::time::timeout_at(deadline, call())
            .await
            .map_err(|_| tonic::Status::deadline_exceeded(timeout_message))?;
        match result {
            Ok(response) => return Ok(response),
            Err(status) => {
                let retry_same = matches!(
                    status.code(),
                    tonic::Code::Unavailable | tonic::Code::DeadlineExceeded
                );
                if !retry_same || tokio::time::Instant::now() + delay >= deadline {
                    return Err(status);
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
        }
    }
}

async fn confirm_with_retry<F, Fut>(
    cdn_key: &str,
    mut confirm: F,
) -> Result<ConfirmAttachmentUploadResponse, tonic::Status>
where
    F: FnMut(ConfirmAttachmentUploadRequest) -> Fut,
    Fut: std::future::Future<Output = Result<ConfirmAttachmentUploadResponse, tonic::Status>>,
{
    retry_idempotent_finalize("Attachment confirmation timed out", move || {
        confirm(ConfirmAttachmentUploadRequest {
            cdn_key: cdn_key.to_owned(),
        })
    })
    .await
}

async fn complete_multipart_with_retry<F, Fut>(
    cdn_key: &str,
    upload_id: &str,
    parts: Vec<chatter_proto::chat_v1::CompletedPart>,
    mut complete: F,
) -> Result<(), tonic::Status>
where
    F: FnMut(CompleteAttachmentMultipartUploadRequest) -> Fut,
    Fut: std::future::Future<Output = Result<(), tonic::Status>>,
{
    retry_idempotent_finalize("Attachment multipart completion timed out", move || {
        complete(CompleteAttachmentMultipartUploadRequest {
            cdn_key: cdn_key.to_owned(),
            upload_id: upload_id.to_owned(),
            parts: parts.clone(),
        })
    })
    .await
}

#[cfg(test)]
mod confirmation_retry_tests {
    use super::*;
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    fn busy() -> tonic::Status {
        tonic::Status::unavailable("service temporarily unavailable")
    }
    #[tokio::test(start_paused = true)]
    async fn confirmation_survives_promotion_lease_using_the_same_key() {
        let start = tokio::time::Instant::now();
        let keys = Arc::new(Mutex::new(Vec::new()));
        let observed = keys.clone();
        let response = confirm_with_retry("fixture-cdn-key", move |request| {
            observed.lock().unwrap().push(request.cdn_key);
            async move {
                if start.elapsed() < Duration::from_secs(305) {
                    Err(busy())
                } else {
                    Ok(ConfirmAttachmentUploadResponse { confirmed: true })
                }
            }
        })
        .await
        .unwrap();
        assert!(response.confirmed);
        let keys = keys.lock().unwrap();
        assert!(keys.len() > 2 && keys.len() < 75);
        assert!(keys.iter().all(|key| key == "fixture-cdn-key"));
    }
    #[tokio::test(start_paused = true)]
    async fn terminal_errors_do_not_retry() {
        for status in [
            tonic::Status::unauthenticated("fixture"),
            tonic::Status::invalid_argument("fixture"),
            tonic::Status::resource_exhausted("fixture"),
            tonic::Status::not_found("fixture"),
        ] {
            let calls = AtomicUsize::new(0);
            let expected = status.code();
            let result = confirm_with_retry("fixture", |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                let status = status.clone();
                async move { Err(status) }
            })
            .await;
            assert_eq!(result.unwrap_err().code(), expected);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }
    #[tokio::test(start_paused = true)]
    async fn transient_confirmation_does_not_depend_on_sanitized_error_text() {
        for first in [
            tonic::Status::unavailable("service temporarily unavailable"),
            tonic::Status::unavailable("generic transport failure"),
            tonic::Status::deadline_exceeded("request deadline exceeded"),
        ] {
            let mut first = Some(first);
            let response = confirm_with_retry("same-key", |request| {
                assert_eq!(request.cdn_key, "same-key");
                let first = first.take();
                async move {
                    match first {
                        Some(status) => Err(status),
                        None => Ok(ConfirmAttachmentUploadResponse { confirmed: true }),
                    }
                }
            })
            .await
            .unwrap();
            assert!(response.confirmed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn perpetual_busy_and_hung_rpc_are_bounded() {
        let start = tokio::time::Instant::now();
        let calls = AtomicUsize::new(0);
        assert!(
            confirm_with_retry("fixture", |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(busy()) }
            })
            .await
            .is_err()
        );
        assert!(start.elapsed() <= Duration::from_secs(330));
        assert!(calls.load(Ordering::SeqCst) < 75);
        let start = tokio::time::Instant::now();
        let result = confirm_with_retry("fixture", |_| std::future::pending()).await;
        assert_eq!(result.unwrap_err().code(), tonic::Code::DeadlineExceeded);
        assert_eq!(start.elapsed(), Duration::from_secs(330));
    }
    #[tokio::test(start_paused = true)]
    async fn dropping_confirmation_stops_future_attempts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let task = tokio::spawn(async move {
            confirm_with_retry("fixture", move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                async { Err(busy()) }
            })
            .await
        });
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let before = calls.load(Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(600)).await;
        assert_eq!(calls.load(Ordering::SeqCst), before);
    }

    #[tokio::test(start_paused = true)]
    async fn complete_multipart_retries_unavailable_with_same_upload_and_stops_on_terminal() {
        let parts = vec![
            chatter_proto::chat_v1::CompletedPart {
                part_number: 1,
                etag: "\"etag-1\"".into(),
            },
            chatter_proto::chat_v1::CompletedPart {
                part_number: 2,
                etag: "\"etag-2\"".into(),
            },
        ];

        // Retries transient Unavailable errors using the exact same cdn_key,
        // upload_id, and parts, succeeding once available.
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        complete_multipart_with_retry("mp-key", "upload-42", parts.clone(), move |req| {
            let n = observed.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.cdn_key, "mp-key");
            assert_eq!(req.upload_id, "upload-42");
            assert_eq!(req.parts.len(), 2);
            async move {
                if n < 3 {
                    Err(busy())
                } else {
                    Ok(())
                }
            }
        })
        .await
        .expect("complete_multipart_with_retry must succeed after transient Unavailable");
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        // Terminal errors do not retry.
        for status in [
            tonic::Status::unauthenticated("auth"),
            tonic::Status::invalid_argument("bad parts"),
            tonic::Status::not_found("missing upload"),
        ] {
            let terminal_calls = AtomicUsize::new(0);
            let expected = status.code();
            let err = complete_multipart_with_retry("mp-key", "upload-42", parts.clone(), |_| {
                terminal_calls.fetch_add(1, Ordering::SeqCst);
                let status = status.clone();
                async move { Err(status) }
            })
            .await
            .unwrap_err();
            assert_eq!(err.code(), expected);
            assert_eq!(terminal_calls.load(Ordering::SeqCst), 1);
        }
    }
}
