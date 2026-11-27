# AGENTS.md: phantomci

A self-hosted CI runner: it polls the repos in its `Repo.toml` and runs each repo's per-branch
workflow (`workflow/<branch>.toml`, e.g. `deploy.toml`) when that branch gets a new commit.

This repository may be public: keep infrastructure details (hosts, clusters, other repos,
credentials) out of it. How the production runner is deployed and operated is documented in the
private `komodoro_infra` repo (`k8s/phantomci`, its `AGENTS.md`) and in the private
infrastructure atlas.

Operational notes that apply anywhere:
- A runner restart interrupts every repo's builds in progress.
- A fresh runner re-clones every repo and builds nothing until a new commit lands on a watched branch
  (push an empty commit to re-trigger).

## Infrastructure atlas: keep it current

`infrastructure-atlas` (private; `git@code.koonts.net:helloimalemur/infrastructure-atlas`, checkout
`~/projects/infrastructure-atlas`) is the source of truth for what runs where. Read its `AGENTS.md`
first. When a change here affects any of the following, update the atlas **in the same piece of
work** (commit and push its `main` too), not later:

- **What runs and where**: a service, host, namespace, cluster, systemd unit, CronJob or image
  added, removed, moved or renamed; how it is built and rolled out.
- **How it is reached**: ports, hostnames, ingress/Istio/Cloudflare routes, firewall rules,
  NetworkPolicies, auth on an endpoint.
- **Identities and secrets**: secret *names and paths* only (never values, not even fragments),
  Elasticsearch users, API-key scopes, who holds which key.
- **Data and event flows**: Elasticsearch indices, infraqueue topics, webhooks, notifications,
  AI/model calls, backups.
- **Security posture**: a new risk gets a `TS-xx` finding in `audit/threat-surface.md`; a fix
  closes its finding with a link to the fixing commit.

Where: the matching page (`docs/applications.md`, `docs/clusters/<cluster>.md`, `docs/flows/*.md`,
`docs/infraqueue.md`, `docs/soar-register.md`, `docs/exposure.md`, `docs/hosts.md`) **and**
`inventory/assets.yaml`; bump the page's snapshot date. If you cannot update it (no access, out of
scope), say so in your final report and name exactly what is now stale.
