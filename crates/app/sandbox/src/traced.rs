//! Spans for the calls of a provider.

use async_trait::async_trait;
use covalence_lib_telemetry::{Failure, Operation, operation};

use crate::{
    capabilities::Exec,
    launch::{Name, SandboxSpec},
    provider::{Error, ProviderCapabilities, SandboxProvider, Status},
    sandbox::Command,
};

/// A provider whose calls are [`covalence_lib_telemetry`] spans.
///
/// Launches also record the image and the resources that the spec asks for.
/// `sandbox.exec` covers starting a command, not how long it runs.
///
/// ```
/// use covalence_app_sandbox::{Traced, capabilities::Exec};
///
/// fn traced(docker: impl Exec) -> impl Exec {
///     Traced::new(docker, "docker")
/// }
/// ```
pub struct Traced<P> {
    provider: P,
    name: &'static str,
    error_type: fn(&Error) -> &'static str,
}

impl<P> Traced<P> {
    /// Trace a provider under this name.
    pub fn new(provider: P, name: &'static str) -> Self {
        Self {
            provider,
            name,
            error_type: Error::kind,
        }
    }

    /// Name errors in `error.type` by this function instead of [`Error::kind`].
    ///
    /// A binding can use the names of its own exceptions.
    pub fn with_error_type(mut self, error_type: fn(&Error) -> &'static str) -> Self {
        self.error_type = error_type;
        self
    }

    async fn call<T>(
        &self,
        span: Operation,
        name: &Name,
        call: impl Future<Output = Result<T, Error>>,
        ok: impl FnOnce(&Operation, &T),
    ) -> Result<T, Error> {
        span.sandbox(name.as_str());
        let failure = |error: &_| Failure::Error((self.error_type)(error).into());
        span.run_async(call, ok, failure).await
    }
}

fn health(span: &Operation, status: &Status) {
    span.health(status.health.as_str());
}

#[async_trait]
impl<P: SandboxProvider> SandboxProvider for Traced<P> {
    fn capabilities(&self) -> ProviderCapabilities {
        self.provider.capabilities()
    }

    async fn launch(&self, name: &Name, spec: &SandboxSpec) -> Result<Status, Error> {
        let span = operation!("sandbox.launch", self.name);
        let policy = &spec.policy;
        let gpu = policy.requirements.gpu.as_ref();
        span.image(&spec.image);
        span.resources(
            policy.cpu_millis.get(),
            policy.memory_mib.get(),
            gpu.map(|gpu| (&*gpu.model, gpu.count.get())),
        );
        self.call(span, name, self.provider.launch(name, spec), health)
            .await
    }

    async fn status(&self, name: &Name) -> Result<Status, Error> {
        let span = operation!("sandbox.status", self.name);
        self.call(span, name, self.provider.status(name), health)
            .await
    }

    async fn stop(&self, name: &Name) -> Result<(), Error> {
        let span = operation!("sandbox.stop", self.name);
        self.call(span, name, self.provider.stop(name), |_, ()| {})
            .await
    }

    async fn suspend(&self, name: &Name) -> Result<Status, Error> {
        let span = operation!("sandbox.suspend", self.name);
        self.call(span, name, self.provider.suspend(name), health)
            .await
    }

    async fn resume(&self, name: &Name) -> Result<Status, Error> {
        let span = operation!("sandbox.resume", self.name);
        self.call(span, name, self.provider.resume(name), health)
            .await
    }
}

impl<P: Exec> Exec for Traced<P> {
    type Child = P::Child;

    async fn spawn(&self, name: &Name, command: Command) -> Result<P::Child, Error> {
        let span = operation!("sandbox.exec", self.name);
        self.call(span, name, self.provider.spawn(name, command), |_, _| {})
            .await
    }
}
