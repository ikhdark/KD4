use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::SessionThreadConfig;
use super::ThreadConfigContext;
use super::ThreadConfigLoadError;
use super::ThreadConfigLoadErrorCode;
use super::ThreadConfigLoader;
use super::ThreadConfigLoaderFuture;
use super::ThreadConfigSource;
use super::UserThreadConfig;
use proto::thread_config_loader_client::ThreadConfigLoaderClient;

#[path = "proto/codex.thread_config.v1.rs"]
mod proto;

const REMOTE_THREAD_CONFIG_LOAD_TIMEOUT: Duration = Duration::from_secs(5);

/// gRPC-backed [`ThreadConfigLoader`] implementation.
#[derive(Clone, Debug)]
pub struct RemoteThreadConfigLoader {
    endpoint: String,
    channel: Arc<tokio::sync::OnceCell<tonic::transport::Channel>>,
}

impl RemoteThreadConfigLoader {
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            channel: Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    async fn client(
        &self,
    ) -> Result<ThreadConfigLoaderClient<tonic::transport::Channel>, ThreadConfigLoadError> {
        let channel = self
            .channel
            .get_or_try_init(|| async {
                let endpoint = tonic::transport::Endpoint::from_shared(self.endpoint.clone())
                    .map_err(connection_error)?;
                let endpoint = if endpoint.uri().scheme_str() == Some("https") {
                    endpoint
                        .tls_config(tonic::transport::ClientTlsConfig::new().with_native_roots())
                        .map_err(connection_error)?
                } else {
                    endpoint
                };
                endpoint.connect().await.map_err(connection_error)
            })
            .await?;
        Ok(ThreadConfigLoaderClient::new(channel.clone()))
    }

    async fn load(
        &self,
        context: ThreadConfigContext,
    ) -> Result<Vec<ThreadConfigSource>, ThreadConfigLoadError> {
        let deadline = tokio::time::Instant::now() + REMOTE_THREAD_CONFIG_LOAD_TIMEOUT;
        let response = tokio::time::timeout_at(deadline, async {
            let mut client = self.client().await?;
            let request = load_thread_config_request(
                context,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )?;
            client.load(request).await.map_err(remote_status_to_error)
        })
        .await
        .map_err(|_| {
            ThreadConfigLoadError::new(
                ThreadConfigLoadErrorCode::Timeout,
                None,
                "remote thread config load timed out",
            )
        })??
        .into_inner();

        response
            .sources
            .into_iter()
            .map(thread_config_source_from_proto)
            .collect()
    }
}

impl ThreadConfigLoader for RemoteThreadConfigLoader {
    fn load(
        &self,
        context: ThreadConfigContext,
    ) -> ThreadConfigLoaderFuture<'_, Vec<ThreadConfigSource>> {
        Box::pin(RemoteThreadConfigLoader::load(self, context))
    }
}

fn load_thread_config_request(
    context: ThreadConfigContext,
    timeout: Duration,
) -> Result<tonic::Request<proto::LoadThreadConfigRequest>, ThreadConfigLoadError> {
    let cwd = context.cwd.as_ref().map(|cwd| {
        cwd.as_path().to_str().map(str::to_owned).ok_or_else(|| {
            ThreadConfigLoadError::new(
                ThreadConfigLoadErrorCode::RequestFailed,
                None,
                "remote thread config requires a Unicode working-directory path",
            )
        })
    }).transpose()?;
    let mut request = tonic::Request::new(proto::LoadThreadConfigRequest {
        thread_id: context.thread_id,
        cwd,
    });
    request.set_timeout(timeout);
    Ok(request)
}

fn connection_error(err: tonic::transport::Error) -> ThreadConfigLoadError {
    ThreadConfigLoadError::new(
        ThreadConfigLoadErrorCode::RequestFailed,
        None,
        format!("failed to connect to remote thread config loader: {err}"),
    )
}

fn remote_status_to_error(status: tonic::Status) -> ThreadConfigLoadError {
    // Tonic maps its local transport deadline to Cancelled but retains the
    // typed cause. A server cancellation alone must remain RequestFailed.
    let mut source = std::error::Error::source(&status);
    while let Some(error) = source {
        if error.is::<tonic::TimeoutExpired>() {
            return ThreadConfigLoadError::new(
                ThreadConfigLoadErrorCode::Timeout,
                None,
                format!("remote thread config request timed out: {status}"),
            )
            .with_grpc_code(status.code());
        }
        source = error.source();
    }
    let code = match status.code() {
        tonic::Code::Unauthenticated | tonic::Code::PermissionDenied => {
            ThreadConfigLoadErrorCode::Auth
        }
        tonic::Code::DeadlineExceeded => ThreadConfigLoadErrorCode::Timeout,
        tonic::Code::Ok
        | tonic::Code::Cancelled
        | tonic::Code::Unknown
        | tonic::Code::InvalidArgument
        | tonic::Code::NotFound
        | tonic::Code::AlreadyExists
        | tonic::Code::ResourceExhausted
        | tonic::Code::FailedPrecondition
        | tonic::Code::Aborted
        | tonic::Code::OutOfRange
        | tonic::Code::Unimplemented
        | tonic::Code::Internal
        | tonic::Code::Unavailable
        | tonic::Code::DataLoss => ThreadConfigLoadErrorCode::RequestFailed,
    };
    ThreadConfigLoadError::new(
        code,
        /*status_code*/ None,
        format!("remote thread config request failed: {status}"),
    )
    .with_grpc_code(status.code())
}

fn thread_config_source_from_proto(
    source: proto::ThreadConfigSource,
) -> Result<ThreadConfigSource, ThreadConfigLoadError> {
    match source.source {
        Some(proto::thread_config_source::Source::Session(config)) => {
            Ok(ThreadConfigSource::Session(SessionThreadConfig {
                features: config.features.into_iter().collect::<BTreeMap<_, _>>(),
            }))
        }
        Some(proto::thread_config_source::Source::User(_)) => {
            Ok(ThreadConfigSource::User(UserThreadConfig::default()))
        }
        None => Err(parse_error("remote thread config omitted source payload")),
    }
}

fn parse_error(message: impl Into<String>) -> ThreadConfigLoadError {
    ThreadConfigLoadError::new(
        ThreadConfigLoadErrorCode::Parse,
        /*status_code*/ None,
        message.into(),
    )
}
