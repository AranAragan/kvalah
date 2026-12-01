use crate::{CancellationToken, Diagnostic, Limits, TransportError, client::full, tls::provider};
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::{Request, Response, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use std::{future::Future, io, net::SocketAddr, sync::Arc};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet, time::timeout};
use tokio_rustls::TlsAcceptor;

/// Isolated HTTPS service for integration and diagnostics. Only explicit loopback
/// listeners are accepted. Caller supplies an ephemeral certificate and PKCS#8 key.
pub struct LocalServer {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    limits: Limits,
}
impl LocalServer {
    pub fn new(
        listener: TcpListener,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        limits: Limits,
    ) -> Result<Self, TransportError> {
        limits.validate()?;
        if !listener.local_addr().is_ok_and(|a| a.ip().is_loopback()) {
            return Err(TransportError::schema());
        }
        let config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|_| TransportError::local(Diagnostic::TlsError))?
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .map_err(|_| TransportError::local(Diagnostic::TlsError))?;
        Ok(Self {
            listener,
            acceptor: TlsAcceptor::from(Arc::new(config)),
            limits,
        })
    }
    pub fn address(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
    pub async fn serve<F, Fut>(self, handler: F, stop: CancellationToken) -> io::Result<()>
    where
        F: Fn(Request<Bytes>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Bytes>> + Send + 'static,
    {
        let limits = self.limits;
        let handler = Arc::new(handler);
        let slots = Arc::new(Semaphore::new(16));
        let mut jobs = JoinSet::new();
        loop {
            tokio::select! { biased;
                _=stop.cancelled()=>break,
                Some(_)=jobs.join_next(),if !jobs.is_empty()=>{},
                accept=self.listener.accept()=>{
                    let(socket,_)=accept?;let Ok(permit)=slots.clone().try_acquire_owned() else {continue;};
                    socket.set_nodelay(true)?;let handler=handler.clone();let tls=self.acceptor.clone();let lim=limits.clone();
                    jobs.spawn(async move {
                        let _permit=permit;
                        let Ok(Ok(stream))=timeout(lim.handshake,tls.accept(socket)).await else{return;};
                        let mut options=http1::Builder::new();
                        options.max_headers(lim.max_headers).max_buf_size(lim.header_bytes).timer(TokioTimer::new()).header_read_timeout(lim.response);
                        let svc=service_fn(move|req:Request<hyper::body::Incoming>| {
                            let handler=handler.clone();let limits=lim.clone();
                            async move {
                                let(parts,body)=req.into_parts();
                                let collected=timeout(limits.read,Limited::new(body,limits.body_bytes).collect()).await;
                                let reply=match collected {
                                    Ok(Ok(input))=>match timeout(limits.response,handler(Request::from_parts(parts,input.to_bytes()))).await {
                                        Ok(r) if r.body().len()<=limits.body_bytes=>r,
                                        Ok(_)=>problem(413,"TOO_LARGE"),Err(_)=>problem(503,"UNAVAILABLE"),
                                    },
                                    Ok(Err(_))=>problem(413,"TOO_LARGE"),Err(_)=>problem(408,"UNAVAILABLE"),
                                };
                                Ok::<_,std::convert::Infallible>(reply.map(full))
                            }
                        });
                        let _=options.serve_connection(TokioIo::new(stream),svc).await;
                    });
                }
            }
        }
        jobs.shutdown().await;
        Ok(())
    }
}
fn problem(status: u16, code: &str) -> Response<Bytes> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Bytes::from(
            serde_json::json!({"error":{"code":code}}).to_string(),
        ))
        .expect("fixed HTTP response")
}
