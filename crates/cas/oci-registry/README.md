# Covalence OCI registry client

Pull and push exact image bytes through
[OCI Distribution v1.1](https://github.com/opencontainers/distribution-spec/tree/v1.1.1).
A content-addressed store (CAS) holds the verified image blobs and filesystem.
A content identifier (CID) identifies a stored block. The image records the
filesystem for one Linux platform.

```sh
covalence-oci pull --cas ./store --ref python:3.13 --platform linux/amd64
covalence-oci push --cas ./store --layout ./layout --ref localhost:5000/demo:v1 --insecure-http
covalence-oci project --cas ./store --manifest sha256:... --out ./rootfs
```

Pull defaults to the selected platform. Use `--closure all` to keep the
whole image graph, including opaque artifacts. Referrers are discovered
separately. Linux also has a `mount` command for the read-only portable tree.

The client reads Docker configuration from `$DOCKER_CONFIG/config.json` or
`~/.docker/config.json`. HTTPS is the default. Only enable `--insecure-http`
for private fixtures. The client sends credentials only to the registry
origin or to an explicitly trusted token realm. External blob requests
are anonymous. Use `--blob-redirect-origin` and `--descriptor-url-origin`
to approve additional origins for their respective requests. The client
connects only to public addresses for these HTTPS requests. Insecure
HTTP fixtures may explicitly approve loopback origins.

The default token endpoint is the registry's `/token`, with its API
authority as the audience. Docker Hub uses `https://auth.docker.io/token`
and `registry.docker.io`. Set `--token-realm URL --token-service NAME`
together when using another endpoint or audience.

Use `covalence-oci pull-referrers --cas ./store --ref REPOSITORY@DIGEST`
to discover and retain standalone artifact closures. The server can
publish imports from this store by digest with
`covalence-oci-serve --cas ./store --admit REPOSITORY@DIGEST`.
