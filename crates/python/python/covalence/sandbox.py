"""Sandboxes: the records that describe one, and the providers that run it."""

import collections.abc
import os
import typing

from ._native import (
    Environment,
    Gateway,
    Gpu,
    Mount,
    NativeProvider,
    Policy,
    ProviderCapabilities,
    SandboxRefusedError,
    SandboxRoot,
    SandboxSpec,
    SandboxUnavailableError,
    Startup,
    Status,
    UnsupportedOptionsError,
    sandbox_name,
)

__all__ = [
    "Environment",
    "Gateway",
    "Gpu",
    "Mount",
    "NativeProvider",
    "Policy",
    "ProviderCapabilities",
    "Providers",
    "SandboxProvider",
    "SandboxRefusedError",
    "SandboxRoot",
    "SandboxSpec",
    "SandboxUnavailableError",
    "Startup",
    "Status",
    "UnsupportedOptionsError",
    "sandbox_name",
]

if os.name == "posix":
    from ._native import Docker as Docker

    __all__ += ["Docker"]


class SandboxProvider(typing.Protocol):
    """Run sandboxes by name. Every call can be repeated safely.

    A caller needs nothing else to run a sandbox, and never has to ask which
    provider it has. Every provider enforces the CPU and memory limits and env.
    Anything else a spec can ask for is an option.

    Calls block. SandboxRefusedError is final. After any other failure, repeat
    the call with the same name.

    A provider that cannot suspend a sandbox can inherit suspend and resume.
    """

    def capabilities(self) -> ProviderCapabilities:
        """Return what this provider can do."""
        ...

    def launch(self, name: str, spec: SandboxSpec, /) -> Status:
        """Start a sandbox, unless one of this name exists, and report on it.

        An existing one is returned as it is, whatever the spec says, even if it
        is suspended. This can return while the sandbox is starting. Call
        spec.check first, so that an option is refused rather than ignored. A
        refused launch leaves nothing behind.
        """
        ...

    def status(self, name: str, /) -> Status:
        """Report on the sandbox of this name without waking it."""
        ...

    def stop(self, name: str, /) -> None:
        """End and remove the sandbox of this name. Absence is success."""
        ...

    def suspend(self, name: str, /) -> Status:
        """Ask for a sandbox that is up to be suspended, and report on it.

        This can return while state is being saved. A sandbox that is not up is
        returned as it is. Raise SandboxRefusedError if capabilities().suspend
        is None.
        """
        raise SandboxRefusedError("the provider cannot suspend a sandbox")

    def resume(self, name: str, /) -> Status:
        """Ask for a suspended sandbox to continue, and report on it.

        The same rules hold as for suspend.
        """
        raise SandboxRefusedError("the provider cannot resume a sandbox")


class Providers(collections.abc.Mapping[str, SandboxProvider]):
    """The sandbox providers an operator installed, by name, best first.

    A request can choose among them, but never add one.
    """

    def __init__(
        self, providers: collections.abc.Mapping[str, SandboxProvider]
    ) -> None:
        self._providers = dict(providers)

    def __getitem__(self, name: str) -> SandboxProvider:
        return self._providers[name]

    def __iter__(self) -> collections.abc.Iterator[str]:
        return iter(self._providers)

    def __len__(self) -> int:
        return len(self._providers)

    def select(self, name: str) -> SandboxProvider:
        """Return a provider, or raise SandboxRefusedError if it is not installed."""
        try:
            return self._providers[name]
        except KeyError:
            raise SandboxRefusedError("the sandbox provider is not installed") from None

    def supporting(self, spec: SandboxSpec) -> "Providers":
        """Return the providers that have every option the spec uses.

        One of them can still refuse the launch, for example because an image
        or a volume does not exist there.
        """
        return Providers(
            {
                name: provider
                for name, provider in self._providers.items()
                if not provider.capabilities().missing(spec)
            }
        )
