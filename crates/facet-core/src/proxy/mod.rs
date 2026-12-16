pub mod checker;
pub mod forwarder;
pub mod geoip;
pub mod parser;
pub mod pool;
pub mod real_ip;
pub mod rotate;
pub mod socks5;

#[cfg(test)]
mod tests;

pub use checker::{
    launch_blocker, real_ip_error, CancelToken, CheckLimiter, CheckerOptions, ProxyChecker,
    MAX_PARALLEL_CHECKS,
};
pub use forwarder::{
    FailureCallback, ForwarderHealth, ForwarderOptions, ProxyForwarder, TrafficSample,
    UpstreamProxy,
};
pub use geoip::{
    is_fatal_proxy_error, parse_provider_response, parse_trace, proxy_status_error, region_name,
    request_via_local_proxy, GeoIpClient, GeoIpOptions, GeoLookupOutcome, GeoProviderId, GeoResult,
    TraceInfo, AUTO_PROVIDER_ORDER, DEFAULT_TRACE_URL, FATAL_PROXY_STATUSES,
};
pub use parser::{
    decode_uri_component, describe_upstream, display_proxy, encode_uri_component, format_host,
    is_http_url, is_ipv4, is_ipv6, is_valid_proxy_host, parse_pasted_proxy, parse_proxy_import,
    parse_proxy_import_with_limit, parse_proxy_line, proxy_endpoint, proxy_key, redact_secrets,
    upstream_url, ParsedProxy, ParsedProxyImport, PastedProxy, PastedProxyField,
};
pub use pool::{ForwarderPool, ForwarderPoolOptions, HealthCallback, TrafficCallback};
pub use real_ip::{
    default_direct_fetcher, normalize_ip, RealIpOptions, RealIpProbe, TraceFetcher, TraceFuture,
    DEFAULT_REAL_IP_URLS,
};
pub use rotate::{build_rotate_result, rotate_ip, RotateOptions, RotateOutcome};
pub use socks5::{connect_socks5, handshake_socks5, Socks5Error, Socks5Reply};
