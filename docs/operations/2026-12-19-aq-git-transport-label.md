# December 19 GitHub transport cause label

Production `github_transport` errors previously carried only reqwest's
generic description, for example `github_transport: error decoding response
body`. That text does not say whether the request timed out, the peer closed
the connection, or name resolution or TLS failed, so a readiness repair could
not tell host load from a network fault.

## Cause classes

The GitHub client (`crates/aq-delivery/src/github/client.rs`) now appends
exactly one cause class to every transport error, for example
`github_transport: error decoding response body (timeout)`. The class comes
from walking the reqwest error's source chain (reqwest `is_timeout`,
`is_connect`, `is_body` and `is_request`, hyper error kinds and
`std::io::ErrorKind`). Only the class is added. The message never includes a
URL, path, query, header or credential, and no text from the source chain is
copied into it.

| Class | Meaning | Usual interpretation |
| --- | --- | --- |
| `timeout` | The client's request timeout expired, before the response or while the body was streaming. | Host load: the GitHub side, the aq-server process or a capped container is too slow. |
| `dns` | The resolver failed for the API host. | Network. |
| `tls` | TCP connected, but the TLS handshake failed or ended early. | Network (an intercepting proxy, or a wrong endpoint). |
| `connection_refused` | Nothing listened on the address. | Network or endpoint configuration. |
| `network_unreachable` | No route to the network or host, or the network is down. | Network. |
| `connection_reset` | The peer reset or aborted the connection, or the pipe broke. | Network. |
| `connection_closed` | The peer closed the connection before the response, or before the promised body length. | Network. |
| `connect` | A connect failure with no more specific cause. | Network. |
| `body` | A body or decode failure with no more specific cause. | Inspect further. |
| `request` | A request failure with no more specific cause. | Inspect further. |
| `other` | Any other reqwest failure. | Inspect further. |

So `timeout` points to host load. `dns`, `connect`, `connection_reset`,
`connection_closed` and `tls` point to the network.

`tls` is inferred from an `InvalidData` or `UnexpectedEof` I/O error during
the connect phase. tokio-rustls reports rustls handshake errors that way, and
aq-delivery does not depend on rustls directly to downcast them. A `dns`
result relies on hyper-util's fixed `dns error` connect message.

Local socket tests in `crates/aq-delivery/src/github/tests/transport.rs`
cover the following cases: timeout before any response, a stalled body
(`timeout`), a body cut short and a hangup before the response (both
`connection_closed`), a refused connection, and a failed TLS handshake.

## Related findings (not changed here)

- aq-git discards git's stderr, so a failing git transfer through aq-git
  reports no cause. That fix belongs to aq-git and is routed separately.
- `compose.yaml` caps `aq-git` at 0.25 CPU and 256 MiB of memory. A full
  aq-server sync was measured at 227 MiB, close to the limit. Under that cap,
  CPU throttling and memory pressure appear as `timeout` here, not as
  network classes. This document does not change any compose limit.
