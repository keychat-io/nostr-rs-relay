# gRPC Extensions Design Document

The relay will be extensible through gRPC endpoints, definable in the
main configuration file.  These will allow external programs to host
logic for deciding things such as, should this event be persisted,
should this connection be allowed, and should this subscription
request be registered.  The primary goal is allow for relay operator
specific functionality that allows them to serve smaller communities
and reduce spam and abuse.

This will likely evolve substantially, the first goal is to get a
basic one-way service that lets an externalized program decide on
event persistence.  This does not represent the final state of gRPC
extensibility in `nostr-rs-relay`.

## Considerations

Write event latency must not be significantly affected.  However, the
primary reason we are implementing this is spam/abuse protection, so
we are willing to tolerate some increase in latency if that protects
us against outages!

The interface should provide enough information to make simple
decisions, without burdening the relay to do extra queries.  The
decision endpoint will be mostly responsible for maintaining state and
gathering additional details.

## Design Overview

A gRPC server may be defined in the `config.toml` file.  If it exists,
the relay will attempt to connect to it and send a message for each
`EVENT` command submitted by clients.  If a successful response is
returned indicating the event is permitted, the relay continues
processing the event as normal.  All existing whitelist, blacklist,
and `NIP-05` validation checks are still performed and MAY still
result in the event being rejected.  If a successful response is
returned indicated the decision is anything other than permit, then
the relay MUST reject the event, and return a command result to the
user (using `NIP-20`) indicating the event was blocked (optionally
providing a message).

Kinds charged by an enabled `pay_to_relay_by_cashu` or `stamp` rule
require an explicit permit, whether or not the client attaches a ticket.
A missing admission server, connection error, timeout, unspecified or
unknown decision rejects these events without storing or broadcasting
them. `grpc.event_admission_timeout_ms` bounds each attempt, including
reconnection, and defaults to 3000 milliseconds (must be positive).

For free kinds, gRPC errors retain the existing fail-open behavior and
local authorization boundaries. A successful response with any decision
other than permit still rejects free events as before. A gas permit only
allows relay processing to continue; it does not acknowledge a database
write. The final WebSocket `OK` reports the relay's actual outcome.

## Keychat stamp rules

The optional `[stamp]` table in `config.toml` advertises a Cashu publication
alternative and the NIP-11 `stamp` exchange extension. The existing sat
publication remains first. The two rules are alternatives, not cumulative
fees. The initial stamp rules are unit `stamp`, cost 1, kinds `[4, 1059]`
and `stamps_per_sat = 10` (1 sat buys 10 stamp). The mint must be an HTTP(S) URL without credentials,
query or fragment; price and exchange ratio must be positive integers and
kinds must be nonempty, unique nonnegative integers. Omit the entire table
to retain the legacy configuration. A present invalid configuration stops
startup instead of falling back to free defaults.

The relay advertises rules; it does not activate client stamp wallets or
implement Cashu wallet state. Keep stamp publication and verification
enabled after issuance, including while the mint reverse proxy pauses new
recharge quotes. Match gas's mint, unit, price and kinds to these rules.
No exchange ratio is sent through gRPC.

Tickets remain the third element of `["EVENT", event, cashu_token]` and
the optional protobuf `Event.cashu` field remains number 8. The relay
forwards the opaque ticket to gas and omits it from stored or broadcast
event JSON. Gas owns ticket validation, settlement and payment deduplication;
the relay continues its normal duplicate-event handling. No event database
schema change is required for SQLite or PostgreSQL.

## Design Details

Currently one procedure call is supported, `EventAdmit`, in the
`Authorization` service.  It accepts the following data in order to
support authorization decisions:

- The event itself
- The client IP that submitted the event
- The client's HTTP origin header, if one exists
- The client's HTTP user agent header, if one exists
- The public key of the client, if `NIP-42` authentication was
  performed (not supported in the relay yet!)
- The `NIP-05` associated with the event's public key, if it is known
  to the relay

A server providing authorization decisions will return the following:

- A decision to permit or deny the event
- An optional message that explains why the event was denied, to be
  transmitted to the client

## Security Issues

There is little attempt to secure this interface, since it is intended
for use processes running on the same host.  It is recommended to
ensure that the gRPC server providing the API is not exposed to the
public Internet.  Authorization server implementations should have
their own security reviews performed.

A slow gRPC server could cause availability issues for event
processing, since this is performed on a single thread.  Avoid any
expensive or long-running processes that could result from submitted
events, since any client can initiate a gRPC call to the service.
