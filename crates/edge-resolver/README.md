# edge-resolver

Tiny HTTP sidecar that nginx calls via `auth_request` to attach an authoritative
`X-1xBTS-MSISDN` header to inbound MMSC requests (and anything else that wants
the same attribution).

The flow lives in <https://1xbts.org/docs/guides/mms>. The short version:

```
phone → nginx (port 80)
          │  auth_request GET /_msisdn?ip=$remote_addr
          ▼
   edge-resolver  ──→  MSC NetworkManagementService.GetPdsnSessionByIp
          │
          ▼  X-1xBTS-MSISDN: <subscriber phone number>
       nginx → upstream (Mbuni MMSC)
```

## Environment

| Var              | Default                   | Purpose                                   |
| ---------------- | ------------------------- | ----------------------------------------- |
| `BIND_ADDR`      | `127.0.0.1:8088`          | Local bind. Always loopback in production. |
| `MGMT_GRPC_ADDR` | `127.0.0.1:17017`         | MSC management gRPC endpoint.             |

In Docker Compose, `fou-nat` defaults `MGMT_GRPC_ADDR` to
`host.docker.internal:17017`. If the MSC uses a different address, set
`MGMT_GRPC_ADDR` to its management endpoint as reachable from the container.
