use std::{
    future::Future,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyctx::AnyCtx;
use anyhow::Context;
use async_trait::async_trait;
use ed25519_dalek::VerifyingKey;
use geph5_broker_protocol::{
    DOMAIN_EXIT_ROUTE, ExitConstraint, ExitDescriptor, ExitRouteDescriptor, GetExitRouteArgs,
    JsonSigned, RouteDescriptor,
};
use isocountry::CountryCode;
use rand::seq::IndexedRandom;
use sillad::{
    Pipe,
    dialer::{Dialer, DialerExt, DynDialer, FailingDialer},
};

use crate::bound_dialer::BoundTcpDialer;
use sillad_conntest::ConnTestDialer;
use sillad_hex::HexDialer;
use sillad_meeklike::MeeklikeDialer;
use sillad_sosistab3::{Cookie, dialer::SosistabDialer};

use crate::{
    auth::get_connect_token,
    broker::broker_client,
    client::{Config, CtxField},
    device_metadata::get_device_metadata,
    dial_logging::{logged_branch, tagged_stage},
    early_death::{EARLY_DEATHS, EarlyDeathTracker},
    ip_family::{self, AbortOnIpv6Down, Ipv6Flight},
    route_cache::{read_cached_exit_route, write_cached_exit_route},
};

/// Short-lived in-memory cache of verified broker exit routes.
///
/// A client context has a fixed exit constraint. Only a verified broker response
/// starts the freshness window. Routes recovered from disk are fallback only.
struct RecentExitRouteCache {
    generation: AtomicU64,
    entries: moka::future::Cache<u64, ExitRouteDescriptor>,
}

impl RecentExitRouteCache {
    fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            entries: moka::future::Cache::builder()
                .time_to_live(Duration::from_secs(60))
                .build(),
        }
    }

    /// Returns the route cached for the current generation, or calls `fetch`
    /// with that generation to produce one.
    ///
    /// `try_get_with` coalesces concurrent callers for the same generation and
    /// leaves failed fetches uncached. Keying by generation means a fetch that
    /// was already in flight when [`Self::invalidate`] ran lands under the old,
    /// unreachable generation instead of repopulating the cache. Passing the
    /// generation to `fetch` also lets disk persistence skip retired fetches.
    async fn get_or_fetch<F, Fut>(
        &self,
        fetch: F,
    ) -> Result<ExitRouteDescriptor, Arc<anyhow::Error>>
    where
        F: FnOnce(u64) -> Fut,
        Fut: Future<Output = anyhow::Result<ExitRouteDescriptor>>,
    {
        let generation = self.generation.load(Ordering::Acquire);
        self.entries
            .try_get_with(generation, fetch(generation))
            .await
    }

    /// Whether `generation` is still current and may update the disk fallback.
    fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }

    /// Discards all cached routes and retires their generation.
    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.entries.invalidate_all();
    }
}

static RECENT_EXIT_ROUTE: CtxField<RecentExitRouteCache> = |_| RecentExitRouteCache::new();

/// Drops the in-memory broker route so the next attempt asks the broker again.
///
/// Advancing the cache generation also fences out broker fetches already in
/// flight. The on-disk cache remains available as a fallback when the broker is
/// unreachable.
pub(crate) fn invalidate_recent_exit_route(ctx: &AnyCtx<Config>) {
    ctx.get(RECENT_EXIT_ROUTE).invalidate();
}

fn format_exit_label(exit: &ExitDescriptor) -> String {
    let ip = exit.b2e_listen.ip();
    if exit.city.is_empty() {
        ip.to_string()
    } else {
        format!("{}/{ip}", exit.city)
    }
}

fn format_route_branch(route: &RouteDescriptor) -> String {
    match route {
        RouteDescriptor::Tcp(addr) => format!("tcp/{addr}"),
        RouteDescriptor::ConnTest { lower, .. } => format_route_branch(lower),
        RouteDescriptor::Sosistab3 { lower, .. } => match lower.as_ref() {
            RouteDescriptor::Tcp(addr) => format!("sosistab3/{addr}"),
            other => format!("sosistab3({})", format_route_branch(other)),
        },
        RouteDescriptor::PlainTls { sni_domain, lower } => {
            let tls = match sni_domain {
                Some(sni) => format!("tls:{sni}"),
                None => "tls".to_string(),
            };
            match lower.as_ref() {
                RouteDescriptor::Tcp(addr) => format!("{tls}/{addr}"),
                other => format!("{tls}({})", format_route_branch(other)),
            }
        }
        RouteDescriptor::Hex { lower } => match lower.as_ref() {
            RouteDescriptor::Tcp(addr) => format!("hex/{addr}"),
            other => format!("hex({})", format_route_branch(other)),
        },
        RouteDescriptor::Meeklike { lower, .. } => match lower.as_ref() {
            RouteDescriptor::Tcp(addr) => format!("meeklike/{addr}"),
            other => format!("meeklike({})", format_route_branch(other)),
        },
        RouteDescriptor::Timeout {
            milliseconds,
            lower,
        } => format!("timeout({milliseconds}ms) {}", format_route_branch(lower)),
        RouteDescriptor::Delay {
            milliseconds: 0,
            lower,
        } => format_route_branch(lower),
        RouteDescriptor::Delay {
            milliseconds,
            lower,
        } => format!("delay({milliseconds}ms) {}", format_route_branch(lower)),
        RouteDescriptor::Fallback(branches) => {
            let parts: Vec<String> = branches.iter().map(format_route_branch).collect();
            format!("fallback[{}]", parts.join(" -> "))
        }
        RouteDescriptor::Race(branches) => {
            let parts: Vec<String> = branches.iter().map(format_route_branch).collect();
            format!("race[{}]", parts.join(", "))
        }
        RouteDescriptor::Other(_) => "other".to_string(),
    }
}

fn route_leaf_endpoint(route: &RouteDescriptor) -> Option<SocketAddr> {
    match route {
        RouteDescriptor::Tcp(addr) => Some(*addr),
        RouteDescriptor::Sosistab3 { lower, .. }
        | RouteDescriptor::PlainTls { lower, .. }
        | RouteDescriptor::Timeout { lower, .. }
        | RouteDescriptor::Delay { lower, .. }
        | RouteDescriptor::ConnTest { lower, .. }
        | RouteDescriptor::Hex { lower }
        | RouteDescriptor::Meeklike { lower, .. } => route_leaf_endpoint(lower),
        RouteDescriptor::Race(_) | RouteDescriptor::Fallback(_) | RouteDescriptor::Other(_) => None,
    }
}

fn summarize_route_branches(
    route: &RouteDescriptor,
    inherited_delay_ms: u64,
    early_deaths: &EarlyDeathTracker,
    out: &mut Vec<String>,
) {
    match route {
        RouteDescriptor::Race(branches) => {
            for b in branches {
                summarize_route_branches(b, inherited_delay_ms, early_deaths, out);
            }
        }
        RouteDescriptor::Delay {
            milliseconds,
            lower,
        } => {
            summarize_route_branches(
                lower,
                inherited_delay_ms + u64::from(*milliseconds),
                early_deaths,
                out,
            );
        }
        other => {
            let mut label = format_route_branch(other);
            if inherited_delay_ms > 0 {
                label = format!("+{inherited_delay_ms}ms {label}");
            }
            if route_leaf_endpoint(other).is_some_and(|addr| early_deaths.is_penalized(addr)) {
                label.push_str(" [penalized]");
            }
            out.push(label);
        }
    }
}

fn log_route_ready(ctx: &AnyCtx<Config>, source: &'static str, exit_route: &ExitRouteDescriptor) {
    let combined = combine_exit_route(
        exit_route.exit.clone(),
        exit_route.route.clone(),
        ctx.init().allow_direct,
    );
    let mut branches = Vec::new();
    summarize_route_branches(&combined, 0, ctx.get(EARLY_DEATHS), &mut branches);
    tracing::info!(
        source,
        exit = %format_exit_label(&exit_route.exit),
        direct = ctx.init().allow_direct,
        branch_count = branches.len(),
        branches = %branches.join(", "),
        "exit route ready"
    );
}

const PREFERRED_FALLBACK_DELAY: Duration = Duration::from_secs(2);

/// Gets a sillad Dialer that produces a single, pre-authentication pipe, as well as the public key.
pub async fn get_dialer(
    ctx: &AnyCtx<Config>,
) -> anyhow::Result<(VerifyingKey, ExitDescriptor, DynDialer)> {
    get_dialer_preferring(ctx, None).await
}

/// Like [`get_dialer`], but when `preferred_addr` is present (and not penalized),
/// tries that endpoint's route branch alone first and falls back to the full route
/// only if it fails or takes longer than [`PREFERRED_FALLBACK_DELAY`].
pub async fn get_dialer_preferring(
    ctx: &AnyCtx<Config>,
    preferred_addr: Option<SocketAddr>,
) -> anyhow::Result<(VerifyingKey, ExitDescriptor, DynDialer)> {
    if let Some(forced) = &ctx.init().diagnostic_route {
        // Never consult the route cache, request another route, or add a direct
        // path when a caller explicitly pins a diagnostic route.
        return Ok((
            forced.exit_pubkey,
            forced.exit.clone(),
            route_to_dialer(ctx, &forced.route),
        ));
    }
    if let ExitConstraint::Direct(dir) = &ctx.init().exit_constraint {
        let (dir, pubkey_hex) = dir
            .split_once('/')
            .context("did not find / in a direct constraint")?;
        let pubkey = VerifyingKey::from_bytes(
            hex::decode(pubkey_hex)
                .context("cannot decode pubkey as hex")?
                .as_slice()
                .try_into()
                .context("pubkey wrong length")?,
        )?;
        let dest_addr = *tokio::net::lookup_host(dir)
            .await?
            .collect::<Vec<_>>()
            .choose(&mut rand::rng())
            .context("could not resolve destination for direct exit connection")?;
        let direct_route = RouteDescriptor::ConnTest {
            ping_count: 1,
            lower: Box::new(RouteDescriptor::Tcp(dest_addr)),
        };
        return Ok((
            pubkey,
            ExitDescriptor {
                c2e_listen: "0.0.0.0:0".parse()?,
                b2e_listen: "0.0.0.0:0".parse()?,
                country: CountryCode::ABW,
                city: "".to_string(),
                load: 0.0,
                expiry: 0,
            },
            route_to_dialer(ctx, &direct_route),
        ));
    }

    let res = ctx
        .get(RECENT_EXIT_ROUTE)
        .get_or_fetch(|generation| fetch_exit_route(ctx, generation))
        .await;

    let exit_route = match res {
        Ok(val) => val,
        Err(err) => {
            tracing::warn!(err = %format_args!("{err:#}"), "failed to get fresh exit route");
            match read_cached_exit_route(ctx, &ctx.init().exit_constraint).await {
                Ok(Some(cached)) => {
                    log_route_ready(ctx, "disk_cache", &cached);
                    cached
                }
                Ok(None) => {
                    anyhow::bail!(
                        "fresh exit route unavailable and no cached route found: {err:#}"
                    );
                }
                Err(cache_err) => {
                    anyhow::bail!(
                        "fresh exit route unavailable ({err:#}) and cached route lookup failed: {cache_err:#}"
                    );
                }
            }
        }
    };

    dialer_from_exit_route(ctx, exit_route, preferred_addr)
}

async fn fetch_exit_route(
    ctx: &AnyCtx<Config>,
    generation: u64,
) -> anyhow::Result<ExitRouteDescriptor> {
    let (_level, conn_token, sig) = get_connect_token(ctx)
        .await
        .context("could not get connect token")?;

    let start = Instant::now();
    // `get_device_metadata` fetches the device's public IP (for the broker's
    // ASN/country bridge tuning). In full-tunnel VPN mode it now resolves
    // checkip over the physical NIC's own DNS servers (see
    // `device_metadata`/`china::resolve_a_physical`), so it succeeds fast even
    // mid-reconnect and is cached per day — no more ~10s `getaddrinfo` hang.
    // The timeout is only a backstop; on any miss we still send at least the
    // `version` (which independently gates a bridge route), never bare null, so
    // a momentary IP miss doesn't also drop the version.
    const METADATA_BUDGET: Duration = Duration::from_secs(2);
    let version_only = || serde_json::json!({ "version": env!("CARGO_PKG_VERSION") });
    let metadata = match tokio::time::timeout(METADATA_BUDGET, get_device_metadata(ctx)).await {
        Ok(Ok(metadata)) => {
            tracing::debug!(
                elapsed_ms = start.elapsed().as_millis(),
                metadata = debug(&metadata),
                "device metadata obtained"
            );
            serde_json::to_value(&metadata)?
        }
        Ok(Err(err)) => {
            tracing::warn!(
                err = %format_args!("{err:#}"),
                "could not get device metadata, proceeding with version only"
            );
            version_only()
        }
        Err(_elapsed) => {
            tracing::warn!(
                budget = ?METADATA_BUDGET,
                "device metadata timed out, proceeding with version only"
            );
            version_only()
        }
    };

    let broker = broker_client(ctx)?;
    let signed_exit_route = broker
        .get_exit_route(GetExitRouteArgs {
            token: conn_token,
            sig,
            exit_constraint: ctx.init().exit_constraint.clone(),
            client_metadata: metadata,
        })
        .await?
        .map_err(|e| anyhow::anyhow!("broker refused to serve exit routes: {e}"))?;
    let exit_route = verify_exit_route(ctx, signed_exit_route)?;

    if ctx.get(RECENT_EXIT_ROUTE).is_current(generation) {
        if let Err(err) =
            write_cached_exit_route(ctx, &ctx.init().exit_constraint, &exit_route).await
        {
            tracing::warn!(err = %format_args!("{err:#}"), "could not persist exit route cache");
        }
    } else {
        tracing::debug!(
            generation,
            "skipping disk cache write for retired exit route"
        );
    }

    log_route_ready(ctx, "broker", &exit_route);
    Ok(exit_route)
}

fn dialer_from_exit_route(
    ctx: &AnyCtx<Config>,
    exit_route: ExitRouteDescriptor,
    preferred_addr: Option<SocketAddr>,
) -> anyhow::Result<(VerifyingKey, ExitDescriptor, DynDialer)> {
    let ExitRouteDescriptor {
        exit_pubkey,
        exit,
        route,
    } = exit_route;

    let combined_routes = combine_exit_route(exit.clone(), route, ctx.init().allow_direct);
    // Prune broker-derived IPv6-only branches before the preferred-route split
    // so an unusable IPv6 preferred address cannot be selected and then block
    // the IPv4 fallback. The raw signed route and disk cache are left untouched;
    // only this attempt's dialer tree is shaped. Explicit diagnostic_route and
    // ExitConstraint::Direct bypass this and are dialed as requested; the
    // allow_direct ConnTest branch added by combine_exit_route is broker-derived
    // and is pruned like any other IPv6 branch.
    let pruned;
    let effective_routes = if !route_contains_ipv6_endpoint(&combined_routes) || ip_family::usable()
    {
        &combined_routes
    } else {
        match prune_ipv6_route(&combined_routes) {
            Some(pruned_route) => {
                tracing::debug!(
                    original = %format_route_branch(&combined_routes),
                    effective = %format_route_branch(&pruned_route),
                    "local IPv6 is unavailable; skipping IPv6-only route branches"
                );
                pruned = pruned_route;
                &pruned
            }
            None if ip_family::recently_unavailable() => {
                anyhow::bail!(
                    "local IPv6 stack/route recently failed and the broker route has no IPv4 branch"
                );
            }
            None => {
                // Avoid turning a false-negative probe into a guaranteed
                // failure when the broker only offered IPv6 routes. Let the
                // real dial and the per-flight IPv6 failure gate handle it.
                tracing::debug!(
                    route = %format_route_branch(&combined_routes),
                    "local IPv6 is unavailable and no IPv4 branch exists; attempting the route as-is"
                );
                &combined_routes
            }
        }
    };
    let bridge_dialer = build_preferring_dialer(ctx, effective_routes, preferred_addr);

    Ok((exit_pubkey, exit, bridge_dialer))
}

fn build_preferring_dialer(
    ctx: &AnyCtx<Config>,
    combined_routes: &RouteDescriptor,
    preferred_addr: Option<SocketAddr>,
) -> DynDialer {
    // Preferred and fallback belong to the same dial attempt and share one
    // IPv6 failure signal, so a preferred-route IPv6 failure aborts pending
    // IPv6-only branches in the fallback too.
    let flight = Ipv6Flight::new();
    if let Some(addr) = preferred_addr
        && !ctx.get(EARLY_DEATHS).is_penalized(addr)
        && let Some((preferred, fallback)) = split_preferred_route(combined_routes, addr)
    {
        tracing::debug!(%addr, "preferring existing bridge route before full race");
        let preferred_dialer = route_to_dialer_with_flight(ctx, &preferred, &flight);
        return match fallback {
            Some(rest) => PreferredDialer {
                preferred: preferred_dialer,
                fallback: route_to_dialer_with_flight(ctx, strip_leading_delay(&rest), &flight),
                fallback_delay: PREFERRED_FALLBACK_DELAY,
            }
            .dynamic(),
            None => preferred_dialer,
        };
    }
    route_to_dialer_with_flight(ctx, combined_routes, &flight)
}

fn strip_leading_delay(route: &RouteDescriptor) -> &RouteDescriptor {
    let mut cur = route;
    while let RouteDescriptor::Delay { lower, .. } = cur {
        cur = lower;
    }
    cur
}

/// Extracts the route branch matching `target` (with any outer `Delay` stripped)
/// along with the remaining route tree excluding that branch.
fn split_preferred_route(
    route: &RouteDescriptor,
    target: SocketAddr,
) -> Option<(RouteDescriptor, Option<RouteDescriptor>)> {
    match route {
        RouteDescriptor::Tcp(addr) => (*addr == target).then(|| (route.clone(), None)),
        RouteDescriptor::Sosistab3 { cookie, lower } => {
            let (pref, rest) = split_preferred_route(lower, target)?;
            Some((
                RouteDescriptor::Sosistab3 {
                    cookie: cookie.clone(),
                    lower: Box::new(pref),
                },
                rest.map(|r| RouteDescriptor::Sosistab3 {
                    cookie: cookie.clone(),
                    lower: Box::new(r),
                }),
            ))
        }
        RouteDescriptor::PlainTls { sni_domain, lower } => {
            let (pref, rest) = split_preferred_route(lower, target)?;
            Some((
                RouteDescriptor::PlainTls {
                    sni_domain: sni_domain.clone(),
                    lower: Box::new(pref),
                },
                rest.map(|r| RouteDescriptor::PlainTls {
                    sni_domain: sni_domain.clone(),
                    lower: Box::new(r),
                }),
            ))
        }
        RouteDescriptor::Timeout {
            milliseconds,
            lower,
        } => {
            let (pref, rest) = split_preferred_route(lower, target)?;
            Some((
                RouteDescriptor::Timeout {
                    milliseconds: *milliseconds,
                    lower: Box::new(pref),
                },
                rest.map(|r| RouteDescriptor::Timeout {
                    milliseconds: *milliseconds,
                    lower: Box::new(r),
                }),
            ))
        }
        RouteDescriptor::Delay {
            milliseconds,
            lower,
        } => {
            let (pref, rest) = split_preferred_route(lower, target)?;
            Some((
                pref,
                rest.map(|r| RouteDescriptor::Delay {
                    milliseconds: *milliseconds,
                    lower: Box::new(r),
                }),
            ))
        }
        RouteDescriptor::ConnTest { ping_count, lower } => {
            let (pref, rest) = split_preferred_route(lower, target)?;
            Some((
                RouteDescriptor::ConnTest {
                    ping_count: *ping_count,
                    lower: Box::new(pref),
                },
                rest.map(|r| RouteDescriptor::ConnTest {
                    ping_count: *ping_count,
                    lower: Box::new(r),
                }),
            ))
        }
        RouteDescriptor::Hex { lower } => {
            let (pref, rest) = split_preferred_route(lower, target)?;
            Some((
                RouteDescriptor::Hex {
                    lower: Box::new(pref),
                },
                rest.map(|r| RouteDescriptor::Hex { lower: Box::new(r) }),
            ))
        }
        RouteDescriptor::Meeklike { key, cfg, lower } => {
            let (pref, rest) = split_preferred_route(lower, target)?;
            Some((
                RouteDescriptor::Meeklike {
                    key: key.clone(),
                    cfg: *cfg,
                    lower: Box::new(pref),
                },
                rest.map(|r| RouteDescriptor::Meeklike {
                    key: key.clone(),
                    cfg: *cfg,
                    lower: Box::new(r),
                }),
            ))
        }
        RouteDescriptor::Race(branches) | RouteDescriptor::Fallback(branches) => {
            let is_race = matches!(route, RouteDescriptor::Race(_));
            for (idx, branch) in branches.iter().enumerate() {
                if let Some((pref, rest_branch)) = split_preferred_route(branch, target) {
                    let mut remaining = Vec::with_capacity(branches.len());
                    for (i, other) in branches.iter().enumerate() {
                        if i == idx {
                            if let Some(r) = rest_branch.clone() {
                                remaining.push(r);
                            }
                        } else {
                            remaining.push(other.clone());
                        }
                    }
                    let rest = match remaining.len() {
                        0 => None,
                        1 => remaining.pop(),
                        _ if is_race => Some(RouteDescriptor::Race(remaining)),
                        _ => Some(RouteDescriptor::Fallback(remaining)),
                    };
                    return Some((pref, rest));
                }
            }
            None
        }
        RouteDescriptor::Other(_) => None,
    }
}

struct PreferredDialer {
    preferred: DynDialer,
    fallback: DynDialer,
    fallback_delay: Duration,
}

#[async_trait]
impl Dialer for PreferredDialer {
    type P = Box<dyn Pipe>;

    async fn dial(&self) -> std::io::Result<Self::P> {
        let pref_fut = self.preferred.dial();
        tokio::pin!(pref_fut);

        tokio::select! {
            res = &mut pref_fut => match res {
                Ok(pipe) => return Ok(pipe),
                Err(err) => {
                    tracing::debug!(err = %err, "preferred route failed immediately, falling back to full race");
                    return self.fallback.dial().await;
                }
            },
            _ = tokio::time::sleep(self.fallback_delay) => {
                tracing::debug!(delay = ?self.fallback_delay, "preferred route slow, racing fallback");
            }
        }

        let fb_fut = self.fallback.dial();
        tokio::pin!(fb_fut);

        tokio::select! {
            res = &mut pref_fut => match res {
                Ok(pipe) => Ok(pipe),
                Err(_) => fb_fut.await,
            },
            res = &mut fb_fut => match res {
                Ok(pipe) => Ok(pipe),
                Err(_) => pref_fut.await,
            },
        }
    }
}

fn verify_exit_route(
    ctx: &AnyCtx<Config>,
    signed: JsonSigned<ExitRouteDescriptor>,
) -> anyhow::Result<ExitRouteDescriptor> {
    signed
        .verify(DOMAIN_EXIT_ROUTE, |their_pk| {
            if let Some(broker_pk) = &ctx.init().broker_keys {
                hex::encode(their_pk.as_bytes()) == broker_pk.master
            } else {
                tracing::warn!("trusting exit route blindly since broker_keys was not provided");
                true
            }
        })
        .context("could not verify exit route")
}

fn combine_exit_route(
    exit: ExitDescriptor,
    route: RouteDescriptor,
    allow_direct: bool,
) -> RouteDescriptor {
    if allow_direct {
        RouteDescriptor::Race(vec![
            RouteDescriptor::ConnTest {
                ping_count: 1,
                lower: Box::new(RouteDescriptor::Tcp(exit.c2e_listen)),
            },
            RouteDescriptor::Delay {
                milliseconds: 1000,
                lower: Box::new(route),
            },
        ])
    } else {
        route
    }
}

fn route_to_dialer(ctx: &AnyCtx<Config>, route: &RouteDescriptor) -> DynDialer {
    // Proactive IPv6 pruning happens in `dialer_from_exit_route` for
    // broker-derived routes only. Explicit direct/diagnostic routes and every
    // runtime rebuild still get the per-flight IPv6 failure gate below.
    route_to_dialer_with_flight(ctx, route, &Ipv6Flight::new())
}

fn route_to_dialer_with_flight(
    ctx: &AnyCtx<Config>,
    route: &RouteDescriptor,
    flight: &Ipv6Flight,
) -> DynDialer {
    // Each race or fallback child is built as a separate branch. Place the
    // early-death delay outside the endpoint's own handshake and timeout, and
    // log once per leaf branch (win or deepest failing stage).
    let mut endpoint = None;
    let dialer = build_dialer(ctx, route, flight, &mut endpoint);
    let dialer = if endpoint.is_some() {
        logged_branch(format_route_branch(route), dialer).dynamic()
    } else {
        dialer
    };
    let dialer = match endpoint.and_then(|addr| ctx.get(EARLY_DEATHS).delay(addr)) {
        Some(delay) => dialer.delay(delay).dynamic(),
        None => dialer,
    };
    // Once any IPv6 Tcp leaf on this dial reports a conclusive local failure,
    // cancel the other IPv6-only branches (including their own delay wrappers).
    // Mixed branches stay untouched so their IPv4 fallback always runs.
    if route_is_ipv6_only(route) {
        AbortOnIpv6Down::new(dialer, flight.clone()).dynamic()
    } else {
        dialer
    }
}

fn route_is_ipv6_only(route: &RouteDescriptor) -> bool {
    match route {
        RouteDescriptor::Tcp(addr) => addr.is_ipv6(),
        RouteDescriptor::Sosistab3 { lower, .. }
        | RouteDescriptor::PlainTls { lower, .. }
        | RouteDescriptor::Timeout { lower, .. }
        | RouteDescriptor::Delay { lower, .. }
        | RouteDescriptor::ConnTest { lower, .. }
        | RouteDescriptor::Hex { lower }
        | RouteDescriptor::Meeklike { lower, .. } => route_is_ipv6_only(lower),
        RouteDescriptor::Race(branches) | RouteDescriptor::Fallback(branches) => {
            !branches.is_empty() && branches.iter().all(route_is_ipv6_only)
        }
        RouteDescriptor::Other(_) => false,
    }
}

fn route_contains_ipv6_endpoint(route: &RouteDescriptor) -> bool {
    match route {
        RouteDescriptor::Tcp(addr) => addr.is_ipv6(),
        RouteDescriptor::Sosistab3 { lower, .. }
        | RouteDescriptor::PlainTls { lower, .. }
        | RouteDescriptor::Timeout { lower, .. }
        | RouteDescriptor::Delay { lower, .. }
        | RouteDescriptor::ConnTest { lower, .. }
        | RouteDescriptor::Hex { lower }
        | RouteDescriptor::Meeklike { lower, .. } => route_contains_ipv6_endpoint(lower),
        RouteDescriptor::Race(branches) | RouteDescriptor::Fallback(branches) => {
            branches.iter().any(route_contains_ipv6_endpoint)
        }
        RouteDescriptor::Other(_) => false,
    }
}

/// Drops branches whose every leaf endpoint is IPv6. Wrappers around a pruned
/// branch (its timeout/delay/conn-test/handshake layers) are dropped with it;
/// wrappers around a surviving IPv4 branch are kept exactly as the broker sent
/// them, including that bridge's own intentional delay.
fn prune_ipv6_route(route: &RouteDescriptor) -> Option<RouteDescriptor> {
    match route {
        RouteDescriptor::Tcp(addr) => (!addr.is_ipv6()).then(|| route.clone()),
        RouteDescriptor::Sosistab3 { cookie, lower } => {
            let lower = prune_ipv6_route(lower)?;
            Some(RouteDescriptor::Sosistab3 {
                cookie: cookie.clone(),
                lower: Box::new(lower),
            })
        }
        RouteDescriptor::PlainTls { sni_domain, lower } => {
            let lower = prune_ipv6_route(lower)?;
            Some(RouteDescriptor::PlainTls {
                sni_domain: sni_domain.clone(),
                lower: Box::new(lower),
            })
        }
        RouteDescriptor::Timeout {
            milliseconds,
            lower,
        } => {
            let lower = prune_ipv6_route(lower)?;
            Some(RouteDescriptor::Timeout {
                milliseconds: *milliseconds,
                lower: Box::new(lower),
            })
        }
        RouteDescriptor::Delay {
            milliseconds,
            lower,
        } => {
            let lower = prune_ipv6_route(lower)?;
            Some(RouteDescriptor::Delay {
                milliseconds: *milliseconds,
                lower: Box::new(lower),
            })
        }
        RouteDescriptor::ConnTest { ping_count, lower } => {
            let lower = prune_ipv6_route(lower)?;
            Some(RouteDescriptor::ConnTest {
                ping_count: *ping_count,
                lower: Box::new(lower),
            })
        }
        RouteDescriptor::Hex { lower } => {
            let lower = prune_ipv6_route(lower)?;
            Some(RouteDescriptor::Hex {
                lower: Box::new(lower),
            })
        }
        RouteDescriptor::Meeklike { key, cfg, lower } => {
            let lower = prune_ipv6_route(lower)?;
            Some(RouteDescriptor::Meeklike {
                key: key.clone(),
                cfg: *cfg,
                lower: Box::new(lower),
            })
        }
        RouteDescriptor::Race(branches) | RouteDescriptor::Fallback(branches) => {
            let is_race = matches!(route, RouteDescriptor::Race(_));
            let mut kept: Vec<RouteDescriptor> =
                branches.iter().filter_map(prune_ipv6_route).collect();
            match kept.len() {
                0 => None,
                1 => kept.pop(),
                _ if is_race => Some(RouteDescriptor::Race(kept)),
                _ => Some(RouteDescriptor::Fallback(kept)),
            }
        }
        // Unknown route variants are left for the broker/client handshake to
        // validate; we cannot prove they are IPv6-only, so never drop them.
        RouteDescriptor::Other(_) => Some(route.clone()),
    }
}

struct Ipv6AwareTcpDialer {
    dest_addr: SocketAddr,
    flight: Ipv6Flight,
}

#[async_trait]
impl Dialer for Ipv6AwareTcpDialer {
    type P = <BoundTcpDialer as Dialer>::P;

    async fn dial(&self) -> std::io::Result<Self::P> {
        match (BoundTcpDialer {
            dest_addr: self.dest_addr,
        })
        .dial()
        .await
        {
            Ok(pipe) => {
                ip_family::note_ipv6_success();
                Ok(pipe)
            }
            Err(err) => {
                if ip_family::is_ipv6_connect_failure(&err) {
                    // Destination-specific failures abort this flight only.
                    // Host-level failures also briefly suppress IPv6 for
                    // subsequent dials so a no-IPv6 host does not pay the
                    // timeout on every retry.
                    if ip_family::is_ipv6_host_unavailable(&err) {
                        ip_family::suppress_for_retry();
                    }
                    self.flight.mark_down();
                }
                Err(err)
            }
        }
    }
}

fn build_dialer(
    ctx: &AnyCtx<Config>,
    route: &RouteDescriptor,
    flight: &Ipv6Flight,
    endpoint: &mut Option<std::net::SocketAddr>,
) -> DynDialer {
    use sillad_native_tls::TlsDialer;

    match route {
        RouteDescriptor::Tcp(addr) => {
            let addr = *addr;
            *endpoint = Some(addr);
            if addr.is_ipv6() {
                tagged_stage(
                    "tcp",
                    Ipv6AwareTcpDialer {
                        dest_addr: addr,
                        flight: flight.clone(),
                    },
                )
                .dynamic()
            } else {
                tagged_stage("tcp", BoundTcpDialer { dest_addr: addr }).dynamic()
            }
        }
        RouteDescriptor::Sosistab3 { cookie, lower } => {
            let inner = build_dialer(ctx, lower, flight, endpoint);
            tagged_stage(
                "sosistab3",
                SosistabDialer {
                    inner,
                    cookie: Cookie::new(cookie),
                },
            )
            .dynamic()
        }
        RouteDescriptor::Race(inside) => inside
            .iter()
            .map(|s| route_to_dialer_with_flight(ctx, s, flight))
            .reduce(|a, b| a.race(b).dynamic())
            .unwrap_or_else(|| FailingDialer.dynamic()),
        RouteDescriptor::Fallback(a) => a
            .iter()
            .map(|s| route_to_dialer_with_flight(ctx, s, flight))
            .reduce(|a, b| a.fallback(b).dynamic())
            .unwrap_or_else(|| FailingDialer.dynamic()),
        RouteDescriptor::Timeout {
            milliseconds,
            lower,
        } => build_dialer(ctx, lower, flight, endpoint)
            .timeout(Duration::from_millis(*milliseconds as _))
            .dynamic(),
        RouteDescriptor::Delay {
            milliseconds,
            lower,
        } => build_dialer(ctx, lower, flight, endpoint)
            .delay(Duration::from_millis((*milliseconds).into()))
            .dynamic(),
        RouteDescriptor::ConnTest { ping_count, lower } => {
            let lower = build_dialer(ctx, lower, flight, endpoint);
            tagged_stage(
                "conntest",
                ConnTestDialer {
                    inner: lower,
                    ping_count: *ping_count as _,
                },
            )
            .dynamic()
        }
        RouteDescriptor::Hex { lower } => {
            let lower = build_dialer(ctx, lower, flight, endpoint);
            tagged_stage("hex", HexDialer { inner: lower }).dynamic()
        }
        RouteDescriptor::Other(_) => FailingDialer.dynamic(),
        RouteDescriptor::PlainTls { sni_domain, lower } => {
            let lower = build_dialer(ctx, lower, flight, endpoint);
            let mut builder = native_tls::TlsConnector::builder();
            builder
                .use_sni(sni_domain.is_some())
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true)
                .min_protocol_version(None)
                .max_protocol_version(Some(native_tls::Protocol::Tlsv12));
            let connector = tokio_native_tls::TlsConnector::from(
                builder.build().expect("could not build TLS connector"),
            );
            tagged_stage(
                "tls",
                TlsDialer::new(
                    lower,
                    connector,
                    sni_domain
                        .clone()
                        .unwrap_or_else(|| "example.com".to_string()),
                ),
            )
            .dynamic()
        }
        RouteDescriptor::Meeklike { key, cfg, lower } => {
            let lower = build_dialer(ctx, lower, flight, endpoint);
            tagged_stage(
                "meeklike",
                MeeklikeDialer {
                    inner: lower.into(),
                    cfg: *cfg,
                    key: *blake3::hash(key.as_bytes()).as_bytes(),
                },
            )
            .dynamic()
        }
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::client::{BrokerKeys, Config};

    fn test_config() -> Config {
        Config {
            socks5_listen: None,
            http_proxy_listen: None,
            pac_listen: None,
            control_listen: None,
            control_listen_unix: None,
            control_listen_pipe: None,
            exit_constraint: ExitConstraint::Auto,
            allow_direct: false,
            diagnostic_route: None,
            cache: None,
            broker: None,
            tunneled_broker: None,
            broker_keys: None,
            port_forward: vec![],
            spoof_dns: false,
            passthrough_china: false,
            allow_lan: true,
            dry_run: true,
            credentials: Default::default(),
            sess_metadata: serde_json::Value::Null,
            task_limit: None,
        }
    }

    fn sample_exit_with_expiry(expiry: u64) -> ExitDescriptor {
        ExitDescriptor {
            c2e_listen: "127.0.0.1:9000".parse().unwrap(),
            b2e_listen: "127.0.0.1:9001".parse().unwrap(),
            country: CountryCode::CAN,
            city: "Toronto".into(),
            load: 0.1,
            expiry,
        }
    }

    fn sample_exit() -> ExitDescriptor {
        sample_exit_with_expiry(1)
    }

    fn sample_exit_route(expiry: u64) -> ExitRouteDescriptor {
        let signing_key = SigningKey::from_bytes(&[7; 32]);
        ExitRouteDescriptor {
            exit_pubkey: signing_key.verifying_key(),
            exit: sample_exit_with_expiry(expiry),
            route: RouteDescriptor::Tcp("127.0.0.1:9002".parse().unwrap()),
        }
    }

    #[test]
    fn ordinary_config_omits_diagnostic_route_for_older_engines() {
        let value = serde_json::to_value(test_config()).unwrap();
        assert!(value.get("diagnostic_route").is_none());
        let decoded: Config = serde_json::from_value(value).unwrap();
        assert!(decoded.diagnostic_route.is_none());
    }

    #[tokio::test]
    async fn diagnostic_route_bypasses_broker_cache_and_direct_constraint() {
        use sillad::dialer::Dialer;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut forced = sample_exit_route(0);
        forced.route = RouteDescriptor::Tcp(listener.local_addr().unwrap());
        let mut cfg = test_config();
        cfg.allow_direct = true;
        cfg.exit_constraint = ExitConstraint::Direct("intentionally invalid".into());
        cfg.diagnostic_route = Some(forced.clone());
        let (key, exit, dialer) = get_dialer(&AnyCtx::new(cfg)).await.unwrap();
        assert_eq!(key, forced.exit_pubkey);
        assert_eq!(exit, forced.exit);
        assert!(dialer.dial().await.is_ok());
    }

    #[tokio::test]
    async fn early_deaths_delay_only_the_affected_race_branch() {
        use sillad::{Pipe, dialer::Dialer};

        let ctx = AnyCtx::new(test_config());
        let bad = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_addr = bad.local_addr().unwrap();
        let good_addr = good.local_addr().unwrap();
        let t0 = Instant::now();
        for i in 0..3 {
            ctx.get(EARLY_DEATHS).record_at(
                bad_addr,
                Duration::from_secs(1),
                t0 + Duration::from_secs(20 * i),
            );
        }

        // The TCP timeout starts after the penalty, so the branch still works alone.
        let branch = RouteDescriptor::Timeout {
            milliseconds: 500,
            lower: Box::new(RouteDescriptor::Tcp(bad_addr)),
        };
        let race = RouteDescriptor::Race(vec![
            branch.clone(),
            RouteDescriptor::Delay {
                milliseconds: 50,
                lower: Box::new(RouteDescriptor::Tcp(good_addr)),
            },
        ]);
        let winner = route_to_dialer(&ctx, &race).dial().await.unwrap();
        assert_eq!(winner.remote_addr().unwrap().parse(), Ok(good_addr));
        let started = Instant::now();
        route_to_dialer(&ctx, &branch).dial().await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn failed_diagnostic_route_cannot_fall_back_to_direct_exit() {
        use sillad::dialer::Dialer;
        let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let mut forced = sample_exit_route(u64::MAX);
        forced.exit.c2e_listen = direct.local_addr().unwrap();
        forced.route = RouteDescriptor::Tcp(closed_addr);
        let mut cfg = test_config();
        cfg.allow_direct = true;
        cfg.diagnostic_route = Some(forced);
        let (_, _, dialer) = get_dialer(&AnyCtx::new(cfg)).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), dialer.dial())
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), direct.accept())
                .await
                .is_err()
        );
    }

    #[test]
    fn verify_exit_route_rejects_bad_signature() {
        let trusted = SigningKey::from_bytes(&[4; 32]);
        let attacker = SigningKey::from_bytes(&[5; 32]);
        let mut cfg = test_config();
        cfg.broker_keys = Some(BrokerKeys {
            master: hex::encode(trusted.verifying_key().as_bytes()),
            mizaru_free: String::new(),
            mizaru_plus: String::new(),
            mizaru_bw: String::new(),
        });
        let ctx = AnyCtx::new(cfg);
        let signed = JsonSigned::new(
            ExitRouteDescriptor {
                exit_pubkey: attacker.verifying_key(),
                exit: sample_exit(),
                route: RouteDescriptor::Tcp("127.0.0.1:9002".parse().unwrap()),
            },
            DOMAIN_EXIT_ROUTE,
            &attacker,
        );
        assert!(verify_exit_route(&ctx, signed).is_err());
    }

    #[test]
    fn combine_exit_route_wraps_direct_path() {
        let exit = sample_exit();
        let combined = combine_exit_route(
            exit.clone(),
            RouteDescriptor::Tcp("127.0.0.1:9002".parse().unwrap()),
            true,
        );
        match combined {
            RouteDescriptor::Race(routes) => {
                assert_eq!(routes.len(), 2);
                match &routes[0] {
                    RouteDescriptor::ConnTest { lower, .. } => match lower.as_ref() {
                        RouteDescriptor::Tcp(addr) => assert_eq!(*addr, exit.c2e_listen),
                        _ => panic!("expected direct tcp route"),
                    },
                    _ => panic!("expected direct route"),
                }
            }
            _ => panic!("expected race route"),
        }
    }

    #[tokio::test]
    async fn recently_fetched_route_is_reused_with_skewed_clocks() {
        for expiry in [0, u64::MAX] {
            let ctx = AnyCtx::new(test_config());
            let cache = ctx.get(RECENT_EXIT_ROUTE);
            let route = sample_exit_route(expiry);
            let first = cache.get_or_fetch(|_| async { Ok(route) }).await.unwrap();
            assert_eq!(first.exit.expiry, expiry);

            let cached = cache
                .get_or_fetch(|_| async { anyhow::bail!("cached route should be reused") })
                .await;
            assert_eq!(cached.unwrap().exit.expiry, expiry);

            let (_, exit, _) = get_dialer(&ctx).await.unwrap();
            assert_eq!(exit.expiry, expiry);
        }
    }

    #[tokio::test]
    async fn invalidating_recent_exit_route_drops_cached_route() {
        let ctx = AnyCtx::new(test_config());
        let cache = ctx.get(RECENT_EXIT_ROUTE);
        cache
            .get_or_fetch(|_| async { Ok(sample_exit_route(123)) })
            .await
            .unwrap();

        invalidate_recent_exit_route(&ctx);

        let fresh = cache
            .get_or_fetch(|_| async { Ok(sample_exit_route(456)) })
            .await
            .unwrap();
        assert_eq!(fresh.exit.expiry, 456);
    }

    #[tokio::test]
    async fn invalidating_recent_exit_route_fences_an_in_flight_fetch() {
        let ctx = AnyCtx::new(test_config());
        let cache = ctx.get(RECENT_EXIT_ROUTE);
        let stale = sample_exit_route(1);
        let fresh = sample_exit_route(2);
        let (fetch_started_tx, fetch_started_rx) = tokio::sync::oneshot::channel();
        let (release_fetch_tx, release_fetch_rx) = tokio::sync::oneshot::channel::<()>();
        let fetched_generation = Arc::new(AtomicU64::new(u64::MAX));
        let generation_slot = Arc::clone(&fetched_generation);

        let fetch_stale = cache.get_or_fetch(move |generation| {
            generation_slot.store(generation, Ordering::Release);
            async move {
                fetch_started_tx.send(()).unwrap();
                release_fetch_rx.await.unwrap();
                Ok(stale)
            }
        });
        let invalidate_and_refetch = async {
            fetch_started_rx.await.unwrap();
            invalidate_recent_exit_route(&ctx);
            let route = cache
                .get_or_fetch(|_| async { Ok(fresh.clone()) })
                .await
                .unwrap();
            assert_eq!(route.exit.expiry, 2);
            release_fetch_tx.send(()).unwrap();
        };

        let (stale_result, ()) = tokio::join!(fetch_stale, invalidate_and_refetch);
        assert_eq!(stale_result.unwrap().exit.expiry, 1);
        assert!(
            !cache.is_current(fetched_generation.load(Ordering::Acquire)),
            "the stale fetch must not persist over the invalidated generation"
        );

        // The stale fetch finished last, but its result landed under the retired
        // generation; the freshly fetched route must still be the cached one.
        let cached = cache
            .get_or_fetch(|_| async { anyhow::bail!("fresh route should be cached") })
            .await
            .unwrap();
        assert_eq!(cached.exit.expiry, 2);
    }

    #[tokio::test]
    async fn preferred_dialer_skips_fallback_when_preferred_succeeds() {
        let preferred = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fallback = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pref_addr = preferred.local_addr().unwrap();
        let fb_addr = fallback.local_addr().unwrap();

        let route = RouteDescriptor::Race(vec![
            RouteDescriptor::Tcp(fb_addr),
            RouteDescriptor::Delay {
                milliseconds: 500,
                lower: Box::new(RouteDescriptor::Tcp(pref_addr)),
            },
        ]);

        let ctx = AnyCtx::new(test_config());
        let dialer = build_preferring_dialer(&ctx, &route, Some(pref_addr));
        let pipe = dialer.dial().await.unwrap();
        assert_eq!(pipe.remote_addr().unwrap().parse(), Ok(pref_addr));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), fallback.accept())
                .await
                .is_err(),
            "fallback bridge should not be contacted when preferred bridge succeeds"
        );
    }

    #[tokio::test]
    async fn preferred_dialer_falls_back_immediately_on_fast_failure() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let fallback = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fb_addr = fallback.local_addr().unwrap();

        let route = RouteDescriptor::Race(vec![
            RouteDescriptor::Tcp(closed_addr),
            RouteDescriptor::Tcp(fb_addr),
        ]);

        let ctx = AnyCtx::new(test_config());
        let dialer = build_preferring_dialer(&ctx, &route, Some(closed_addr));
        let started = Instant::now();
        let pipe = dialer.dial().await.unwrap();
        assert_eq!(pipe.remote_addr().unwrap().parse(), Ok(fb_addr));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "fast failure should fall back without waiting for PREFERRED_FALLBACK_DELAY"
        );
    }

    #[tokio::test]
    async fn preferred_dialer_races_fallback_when_preferred_is_slow() {
        let fallback = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fb_addr = fallback.local_addr().unwrap();
        let slow_preferred = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pref_addr = slow_preferred.local_addr().unwrap();

        let dialer = PreferredDialer {
            preferred: BoundTcpDialer {
                dest_addr: pref_addr,
            }
            .delay(Duration::from_secs(5))
            .dynamic(),
            fallback: BoundTcpDialer { dest_addr: fb_addr }.dynamic(),
            fallback_delay: Duration::from_millis(50),
        };
        let started = Instant::now();
        let pipe = dialer.dial().await.unwrap();
        assert_eq!(pipe.remote_addr().unwrap().parse(), Ok(fb_addr));
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    fn route_json(route: &RouteDescriptor) -> serde_json::Value {
        serde_json::to_value(route).unwrap()
    }

    fn ipv6_branch(delay_ms: u32) -> RouteDescriptor {
        RouteDescriptor::Delay {
            milliseconds: delay_ms,
            lower: Box::new(RouteDescriptor::Sosistab3 {
                cookie: "v6-cookie".into(),
                lower: Box::new(RouteDescriptor::Tcp(
                    "[2001:41d0:304:300::469f]:29336".parse().unwrap(),
                )),
            }),
        }
    }

    #[test]
    fn pruning_ipv6_keeps_ipv4_fallback_delay_and_conn_test() {
        let v4_exit: SocketAddr = "88.216.197.28:18000".parse().unwrap();
        let v4_bridge: SocketAddr = "51.44.222.28:29878".parse().unwrap();
        let v6: SocketAddr = "[2001:41d0:304:300::469f]:29336".parse().unwrap();

        // Mirrors the observed broker route: IPv6 is preferred under a 5s
        // timeout; the IPv4 bridge carries its own 5000+50ms bridge delay.
        let route = RouteDescriptor::Race(vec![
            RouteDescriptor::ConnTest {
                ping_count: 1,
                lower: Box::new(RouteDescriptor::Tcp(v4_exit)),
            },
            RouteDescriptor::Fallback(vec![
                RouteDescriptor::Timeout {
                    milliseconds: 5000,
                    lower: Box::new(RouteDescriptor::Delay {
                        milliseconds: 5000,
                        lower: Box::new(RouteDescriptor::Sosistab3 {
                            cookie: "v6-cookie".into(),
                            lower: Box::new(RouteDescriptor::Tcp(v6)),
                        }),
                    }),
                },
                RouteDescriptor::Delay {
                    milliseconds: 5050,
                    lower: Box::new(RouteDescriptor::Sosistab3 {
                        cookie: "v4-cookie".into(),
                        lower: Box::new(RouteDescriptor::Tcp(v4_bridge)),
                    }),
                },
            ]),
            ipv6_branch(6000),
        ]);

        let expected = RouteDescriptor::Race(vec![
            RouteDescriptor::ConnTest {
                ping_count: 1,
                lower: Box::new(RouteDescriptor::Tcp(v4_exit)),
            },
            // Only the IPv6 primary and its timeout/delay wrapper disappear;
            // the IPv4 bridge's own 5050ms delay must remain.
            RouteDescriptor::Delay {
                milliseconds: 5050,
                lower: Box::new(RouteDescriptor::Sosistab3 {
                    cookie: "v4-cookie".into(),
                    lower: Box::new(RouteDescriptor::Tcp(v4_bridge)),
                }),
            },
        ]);

        let pruned = prune_ipv6_route(&route).expect("IPv4 branches must survive");
        assert_eq!(route_json(&pruned), route_json(&expected));
        assert!(!route_is_ipv6_only(&pruned));
    }

    #[test]
    fn pruning_keeps_wrappers_around_surviving_ipv4_and_unknown_routes() {
        let v4: SocketAddr = "51.44.222.28:29878".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();

        // A timeout around a mixed race still bounds the surviving IPv4 leg.
        let wrapped_mixed = RouteDescriptor::Timeout {
            milliseconds: 5000,
            lower: Box::new(RouteDescriptor::Race(vec![
                RouteDescriptor::Tcp(v6),
                RouteDescriptor::Tcp(v4),
            ])),
        };
        let expected_wrapped = RouteDescriptor::Timeout {
            milliseconds: 5000,
            lower: Box::new(RouteDescriptor::Tcp(v4)),
        };
        assert_eq!(
            route_json(&prune_ipv6_route(&wrapped_mixed).unwrap()),
            route_json(&expected_wrapped)
        );

        // Unknown variants cannot be proven IPv6-only and must be preserved.
        let other = RouteDescriptor::Other(serde_json::json!({"custom": "x"}));
        assert_eq!(
            route_json(&prune_ipv6_route(&other).unwrap()),
            route_json(&other)
        );
        let mixed_unknown =
            RouteDescriptor::Fallback(vec![RouteDescriptor::Tcp(v6), other.clone()]);
        assert_eq!(
            route_json(&prune_ipv6_route(&mixed_unknown).unwrap()),
            route_json(&other)
        );
    }

    #[test]
    fn pruning_drops_routes_that_only_contain_ipv6() {
        let v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let only_ipv6 = RouteDescriptor::Race(vec![RouteDescriptor::Tcp(v6), ipv6_branch(1000)]);
        assert!(route_is_ipv6_only(&only_ipv6));
        assert!(prune_ipv6_route(&only_ipv6).is_none());
    }

    #[test]
    fn pruning_keeps_ipv4_direct_path_when_broker_route_is_ipv6_only() {
        let exit = sample_exit();
        let v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let combined = combine_exit_route(exit.clone(), RouteDescriptor::Tcp(v6), true);
        let pruned = prune_ipv6_route(&combined).expect("direct IPv4 path survives");
        let expected = RouteDescriptor::ConnTest {
            ping_count: 1,
            lower: Box::new(RouteDescriptor::Tcp(exit.c2e_listen)),
        };
        assert_eq!(route_json(&pruned), route_json(&expected));
    }

    #[tokio::test]
    async fn pruned_ipv6_fallback_reaches_ipv4_without_the_timeout_wait() {
        let good = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good_addr = good.local_addr().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:9".parse().unwrap();
        let route = RouteDescriptor::Fallback(vec![
            RouteDescriptor::Timeout {
                milliseconds: 5000,
                lower: Box::new(RouteDescriptor::Delay {
                    milliseconds: 5000,
                    lower: Box::new(RouteDescriptor::Tcp(v6)),
                }),
            },
            RouteDescriptor::Delay {
                milliseconds: 80,
                lower: Box::new(RouteDescriptor::Tcp(good_addr)),
            },
        ]);

        let pruned = prune_ipv6_route(&route).unwrap();
        let ctx = AnyCtx::new(test_config());
        let dialer =
            route_to_dialer_with_flight(&ctx, &pruned, &crate::ip_family::Ipv6Flight::new());
        let started = Instant::now();
        let pipe = dialer.dial().await.unwrap();
        assert_eq!(pipe.remote_addr().unwrap().parse(), Ok(good_addr));
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(80));
        assert!(
            elapsed < Duration::from_secs(2),
            "pruned route must not wait for the 5s IPv6 timeout: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn flight_aborts_pending_ipv6_only_branch_during_delay() {
        let ctx = AnyCtx::new(test_config());
        let flight = crate::ip_family::Ipv6Flight::new();
        let route = RouteDescriptor::Delay {
            milliseconds: 5000,
            lower: Box::new(RouteDescriptor::Tcp("[2001:db8::1]:9".parse().unwrap())),
        };
        let dialer = route_to_dialer_with_flight(&ctx, &route, &flight);
        let flight_for_trigger = flight.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            flight_for_trigger.mark_down();
        });

        let started = Instant::now();
        let err = match dialer.dial().await {
            Ok(_) => panic!("IPv6-only branch should have been aborted"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), std::io::ErrorKind::AddrNotAvailable);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "IPv6-only delay must be cancelled when IPv6 is known down"
        );
    }

    #[tokio::test]
    async fn mixed_fallback_still_uses_ipv4_when_ipv6_flight_is_down() {
        let good = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good_addr = good.local_addr().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:9".parse().unwrap();
        let route = RouteDescriptor::Fallback(vec![
            RouteDescriptor::Timeout {
                milliseconds: 5000,
                lower: Box::new(RouteDescriptor::Delay {
                    milliseconds: 5000,
                    lower: Box::new(RouteDescriptor::Tcp(v6)),
                }),
            },
            RouteDescriptor::Delay {
                milliseconds: 80,
                lower: Box::new(RouteDescriptor::Tcp(good_addr)),
            },
        ]);
        let ctx = AnyCtx::new(test_config());
        let flight = crate::ip_family::Ipv6Flight::new();
        flight.mark_down();
        let dialer = route_to_dialer_with_flight(&ctx, &route, &flight);
        let started = Instant::now();
        let pipe = dialer.dial().await.unwrap();
        assert_eq!(pipe.remote_addr().unwrap().parse(), Ok(good_addr));
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(80));
        assert!(
            elapsed < Duration::from_secs(2),
            "mixed fallback must reach IPv4 without the IPv6 timeout: {elapsed:?}"
        );
    }
}
