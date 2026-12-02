import { useCallback, useEffect, useMemo, useState } from 'react'
import { Link, useNavigate } from 'react-router-dom'
import { api } from '../api'
import { Icon } from '../components/Icons'
import PageHeader from '../components/PageHeader'
import StatCard from '../components/StatCard'
import ActivityLog from '../components/ActivityLog'
import { ResourceBars, formatMetric, metricPercent } from '../components/ResourceBars'
import { placeholderSummary, formatK8sVersion } from '../components/ClusterCard'
import { formatProviderKind, providerKindGlyph } from '../components/ClusterMetaBadges'
import { clusterFleetStatus, resolveAvailability } from '../components/ClusterStatusBadges'
import { useMgmtRefresh } from '../hooks/useMgmtEvents'
import { readSessionJson, writeSessionJson } from '../utils/sessionCache'

const CACHE_CLUSTERS = 'pertisk_dash_clusters'
const CACHE_PROVIDERS = 'pertisk_dash_providers'
const CACHE_RESOURCES = 'pertisk_dash_resources'
const CACHE_PROVIDER_RES = 'pertisk_dash_provider_res'

function availTone(availability) {
  if (availability === 'online') return 'ok'
  if (availability === 'offline') return 'err'
  return 'warn'
}

function placeholderProvider(p) {
  const empty = {
    used: null,
    total: null,
    percent: null,
    unit: '',
    display_used: null,
    display_total: null,
    error: null,
  }
  return {
    provider_id: p.id,
    provider_name: p.name,
    kind: p.kind,
    node: p.node,
    storage: p.storage,
    availability: p.availability || 'unknown',
    cpu: { ...empty, unit: 'cores' },
    memory: { ...empty, unit: 'GiB' },
    disk: { ...empty, unit: 'GiB' },
    error: null,
  }
}

function avgPercent(rows, key) {
  const vals = rows.map((row) => metricPercent(row[key])).filter((n) => n != null)
  if (!vals.length) return null
  return Math.round(vals.reduce((sum, n) => sum + n, 0) / vals.length)
}

function CapacityGauge({ pct }) {
  const ratio = pct == null ? 0 : Math.min(Math.max(pct, 0), 100) / 100
  const ticks = 41
  return (
    <div className="gauge" aria-label={pct == null ? 'Average CPU unknown' : `${pct}% average CPU`}>
      <svg viewBox="0 0 220 120" aria-hidden="true">
        {Array.from({ length: ticks }, (_, i) => {
          const t = i / (ticks - 1)
          const a = Math.PI * (1 - t)
          const r1 = 78
          const r2 = i % 5 === 0 ? 100 : 96
          const on = pct != null && t <= ratio
          const round = (n) => Math.round(n * 100) / 100
          return (
            <line
              key={i}
              x1={round(110 + r1 * Math.cos(a))}
              y1={round(110 - r1 * Math.sin(a))}
              x2={round(110 + r2 * Math.cos(a))}
              y2={round(110 - r2 * Math.sin(a))}
              strokeWidth={3}
              strokeLinecap="round"
              className={on ? (t > 0.8 ? 'tick warn' : 'tick on') : 'tick'}
            />
          )
        })}
      </svg>
      <div className="gauge-copy">
        <strong>{pct == null ? '—' : `${pct}%`}</strong>
        <small>avg CPU</small>
      </div>
    </div>
  )
}

function FleetClusterRow({ summary, onOpen }) {
  const { label, tone } = clusterFleetStatus(summary.status, summary.availability)
  const nodes =
    Number(summary.node_count) ||
    (Number(summary.controlplanes) || 0) + (Number(summary.workers) || 0)
  const provider =
    [formatProviderKind(summary.provider_kind), summary.provider_name].filter(Boolean).join(' · ') ||
    '—'
  const ver = formatK8sVersion(summary.k8s_version) || '—'

  return (
    <button type="button" className="fleet-row" onClick={onOpen}>
      <div className="fleet-cell fleet-cell-name">
        <span className={`fleet-dot ${tone}`} aria-hidden />
        <span className="fleet-name">{summary.cluster_name}</span>
      </div>
      <span className="fleet-cell fleet-cell-meta">{provider}</span>
      <span className="fleet-cell">{nodes} nodes</span>
      <span className="fleet-cell">{ver}</span>
      <span className={`fleet-cell fleet-status ${tone}`}>{label}</span>
      <div className="fleet-cell fleet-cell-bars">
        <ResourceBars cpu={summary.cpu} memory={summary.memory} disk={summary.disk} />
      </div>
    </button>
  )
}



export default function Dashboard() {
  const nav = useNavigate()
  const [clusters, setClusters] = useState(() => readSessionJson(CACHE_CLUSTERS, []))
  const [providers, setProviders] = useState(() => readSessionJson(CACHE_PROVIDERS, []))
  const [resources, setResources] = useState(() => readSessionJson(CACHE_RESOURCES, []))
  const [providerRes, setProviderRes] = useState(() => readSessionJson(CACHE_PROVIDER_RES, []))
  const [listLoading, setListLoading] = useState(() => {
    const cached = readSessionJson(CACHE_CLUSTERS, null)
    return !Array.isArray(cached)
  })
  const [resourcesErr, setResourcesErr] = useState('')
  const [resourcesLoading, setResourcesLoading] = useState(false)
  const [filter, setFilter] = useState('')

  const load = useCallback(() => {
    Promise.all([
      api('/clusters').catch(() => []),
      api('/providers').catch(() => []),
    ]).then(([c, p]) => {
      const nextClusters = Array.isArray(c) ? c : []
      const nextProviders = Array.isArray(p) ? p : []
      setClusters(nextClusters)
      setProviders(nextProviders)
      writeSessionJson(CACHE_CLUSTERS, nextClusters)
      writeSessionJson(CACHE_PROVIDERS, nextProviders)
      setListLoading(false)
    })
  }, [])

  const loadResources = useCallback(() => {
    setResourcesLoading(true)
    api('/dashboard/resources')
      .then((rows) => {
        if (Array.isArray(rows)) {
          setResources(rows)
          writeSessionJson(CACHE_RESOURCES, rows)
        }
        setResourcesErr('')
      })
      .catch((e) => {
        const msg = e.message || 'failed to load resources'
        if (/failed to fetch|networkerror|load failed|sending request/i.test(msg)) {
          setResourcesErr('Cannot reach management API — is pertisk-mgmt running?')
        } else {
          setResourcesErr(msg)
        }
      })
      .finally(() => setResourcesLoading(false))
  }, [])

  const loadProviderResources = useCallback(() => {
    api('/dashboard/providers')
      .then((rows) => {
        if (Array.isArray(rows)) {
          setProviderRes(rows)
          writeSessionJson(CACHE_PROVIDER_RES, rows)
        }
      })
      .catch(() => {})
  }, [])

  useEffect(() => {
    load()
    loadResources()
    loadProviderResources()
  }, [load, loadResources, loadProviderResources])

  useMgmtRefresh(() => {
    load()
    loadResources()
    loadProviderResources()
  })

  const displayResources = useMemo(() => {
    if (clusters.length === 0) return []
    const byId = new Map(resources.map((r) => [r.cluster_id, r]))
    return clusters.map((c) => {
      const live = byId.get(c.id) || placeholderSummary(c)
      return {
        ...live,
        provider_kind: c.provider_kind,
        provider_name: c.provider_name,
        arch: c.arch,
        vip: c.vip,
        controlplanes: c.controlplanes,
        workers: c.workers,
        k8s_version: c.k8s_version,
        status: c.status || live.status,
        availability: resolveAvailability(live.availability, c.availability),
      }
    })
  }, [resources, clusters])

  const filteredClusters = useMemo(() => {
    const q = filter.trim().toLowerCase()
    if (!q) return displayResources
    return displayResources.filter((s) => {
      const hay = [
        s.cluster_name,
        s.provider_name,
        s.provider_kind,
        s.status,
        s.availability,
        formatK8sVersion(s.k8s_version),
      ]
        .filter(Boolean)
        .join(' ')
        .toLowerCase()
      return hay.includes(q)
    })
  }, [displayResources, filter])

  const ready = clusters.filter((c) => c.status === 'ready').length
  const online = displayResources.filter((c) => c.availability === 'online').length
  const cps = clusters.reduce((n, c) => n + (c.controlplanes || 0), 0)
  const wks = clusters.reduce((n, c) => n + (c.workers || 0), 0)
  const totalNodes = cps + wks
  const providersOnline = providers.filter((p) => p.availability === 'online').length
  const attention = displayResources.filter(
    (c) =>
      ['error', 'degraded', 'failed', 'provisioning'].includes(c.status) ||
      c.availability === 'offline',
  ).length
  const dashNum = listLoading && clusters.length === 0
  const provisioning = clusters.filter((c) => c.status === 'provisioning').length
  const providerKinds = new Set(providers.map((p) => p.kind).filter(Boolean)).size

  const displayProviders = useMemo(() => {
    if (providers.length === 0) return []
    const byId = new Map(providerRes.map((r) => [r.provider_id, r]))
    return providers.map((p) => {
      const live = byId.get(p.id) || placeholderProvider(p)
      return {
        ...live,
        availability: resolveAvailability(live.availability, p.availability),
      }
    })
  }, [providerRes, providers])

  const cpuAvg = avgPercent(displayResources, 'cpu')
  const memAvg = avgPercent(displayResources, 'memory')
  const diskAvg = avgPercent(displayResources, 'disk')

  const systemStatus = [
    {
      label: 'API server',
      ok: !resourcesErr,
      text: resourcesErr ? 'Unreachable' : 'Operational',
    },
    {
      label: 'Clusters online',
      ok: online === clusters.length && clusters.length > 0,
      text: dashNum ? '—' : `${online} / ${clusters.length || 0}`,
    },
    {
      label: 'Provider connection',
      ok: providersOnline > 0 || providers.length === 0,
      text: dashNum ? '—' : `${providersOnline} of ${providers.length} online`,
    },
    {
      label: 'Attention needed',
      ok: attention === 0,
      text: dashNum ? '—' : attention === 0 ? 'None' : `${attention} cluster${attention === 1 ? '' : 's'}`,
    },
  ]

  return (
    <div className="dash-page dash-page-vela">
      <PageHeader
        title="Fleet overview"
        description={
          dashNum
            ? 'Loading your Kubernetes infrastructure…'
            : `${clusters.length} cluster${clusters.length === 1 ? '' : 's'} across ${providerKinds || providers.length} hypervisor target${(providerKinds || providers.length) === 1 ? '' : 's'}.`
        }
        actions={
          <>
            <span className="live-label">
              <i /> Live
            </span>
            <button
              type="button"
              className="secondary btn-icon"
              onClick={() => {
                load()
                loadResources()
                loadProviderResources()
              }}
              disabled={resourcesLoading}
            >
              <Icon name="refresh" size={16} /> Refresh
            </button>
            <Link className="btn btn-icon" to="/clusters?new=1">
              <Icon name="plus" size={16} /> New cluster
            </Link>
          </>
        }
      />

      <section className="stat-grid">
        <StatCard
          icon="clusters"
          tone="violet"
          label="Clusters"
          value={dashNum ? '—' : clusters.length}
          delta={dashNum ? undefined : `${online} online`}
          deltaTone="good"
          hint={dashNum ? undefined : `${ready} ready`}
        />
        <StatCard
          icon="machines"
          tone="cyan"
          label="Nodes"
          value={dashNum ? '—' : totalNodes}
          delta={dashNum || !provisioning ? undefined : `${provisioning} provisioning`}
          deltaTone={provisioning ? 'bad' : undefined}
          hint={
            dashNum
              ? undefined
              : `${Math.max(0, totalNodes - provisioning)} ready`
          }
        />
        <StatCard
          icon="providers"
          tone="pink"
          label="Providers"
          value={dashNum ? '—' : providers.length}
          delta={dashNum ? undefined : `${providersOnline} online`}
          deltaTone={providersOnline > 0 || providers.length === 0 ? 'good' : 'bad'}
          hint={dashNum ? undefined : `${providerKinds || providers.length} kinds`}
        />
        <StatCard
          icon="alert"
          tone="amber"
          label="Attention"
          value={dashNum ? '—' : attention}
          valueTone={attention > 0 ? 'warn' : undefined}
          delta={dashNum ? undefined : attention === 0 ? 'All clear' : 'Needs review'}
          deltaTone={attention > 0 ? 'bad' : 'good'}
          hint={
            dashNum
              ? undefined
              : attention === 0
                ? 'No degraded clusters'
                : provisioning
                  ? 'Provisioning or degraded'
                  : 'Review cluster health'
          }
        />
      </section>

      <div className="dash-main-grid">
        <section className="fleet-panel dash-panel-card">
          <div className="fleet-panel-head">
            <div className="fleet-panel-title-row">
              <div>
                <h2 className="fleet-panel-title">Clusters</h2>
                <p className="fleet-panel-sub muted">
                  {dashNum ? 'Loading…' : `${filteredClusters.length} shown · ${clusters.length} total`}
                </p>
              </div>
              <Link to="/clusters" className="section-link">
                View all
              </Link>
            </div>
            <div className="fleet-filter">
              <Icon name="search" size={14} />
              <input
                type="search"
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
                placeholder="Filter clusters…"
                aria-label="Filter clusters"
              />
            </div>
          </div>
          {resourcesErr && <div className="error fleet-panel-err">{resourcesErr}</div>}
          {listLoading && clusters.length === 0 ? (
            <div className="fleet-empty muted">Loading clusters…</div>
          ) : (
            <div className="fleet-scroll">
              <div className="fleet-table fleet-table-clusters">
                <div className="fleet-head" aria-hidden>
                  <span>Cluster</span>
                  <span>Provider</span>
                  <span>Nodes</span>
                  <span>Version</span>
                  <span>Status</span>
                  <span>Resources</span>
                </div>
                <div
                  className={`fleet-body${clusters.length === 0 || filteredClusters.length === 0 ? ' fleet-lattice-empty' : ''}`}
                >
                  {clusters.length === 0 ? (
                    <div className="fleet-empty dash-empty-rich">
                      <span className="dash-empty-icon" aria-hidden>
                        <Icon name="clusters" size={22} />
                      </span>
                      <p>
                        No clusters yet. Connect a hypervisor, then create your first HA cluster.
                      </p>
                      <div className="dash-empty-actions">
                        <Link className="btn secondary btn-icon" to="/providers">
                          <Icon name="providers" size={16} /> Add provider
                        </Link>
                        <Link className="btn btn-icon" to="/clusters?new=1">
                          <Icon name="plus" size={16} /> New cluster
                        </Link>
                      </div>
                    </div>
                  ) : filteredClusters.length === 0 ? (
                    <div className="fleet-empty muted">No clusters match this filter.</div>
                  ) : (
                    filteredClusters.map((s) => (
                      <FleetClusterRow
                        key={s.cluster_id}
                        summary={s}
                        onOpen={() => nav(`/clusters/${s.cluster_id}`)}
                      />
                    ))
                  )}
                </div>
              </div>
            </div>
          )}
        </section>

        <aside className="dash-side-stack">
          <section className="fleet-panel dash-panel-card dash-capacity-card">
            <div className="fleet-panel-head">
              <div>
                <h2 className="fleet-panel-title">Capacity</h2>
                <p className="fleet-panel-sub muted">Average use across clusters</p>
              </div>
            </div>
            <CapacityGauge pct={cpuAvg} />
            <div className="capacity-legend">
              <span>
                <i className="tone-cpu" /> CPU <b>{cpuAvg == null ? '—' : `${cpuAvg}%`}</b>
              </span>
              <span>
                <i className="tone-mem" /> Memory <b>{memAvg == null ? '—' : `${memAvg}%`}</b>
              </span>
              <span>
                <i className="tone-disk" /> Disk <b>{diskAvg == null ? '—' : `${diskAvg}%`}</b>
              </span>
            </div>
            <div className="gauge-foot">
              <span>
                Online <b>{dashNum ? '—' : `${online}/${clusters.length || 0}`}</b>
              </span>
              <Link className="section-link" to="/clusters">
                View clusters
              </Link>
            </div>
          </section>
          <section className="fleet-panel dash-panel-card">
            <div className="fleet-panel-head">
              <div>
                <h2 className="fleet-panel-title">System</h2>
                <p className="fleet-panel-sub muted">Control plane checks</p>
              </div>
            </div>
            <div className="sys-status-list dash-side-status">
              {systemStatus.map((item) => (
                <div key={item.label} className="sys-status-row">
                  <span className="sys-status-label">{item.label}</span>
                  <span className={`sys-status-value ${item.ok ? 'ok' : 'warn'}`}>
                    <span className="dot" aria-hidden />
                    {item.text}
                  </span>
                </div>
              ))}
            </div>
          </section>
        </aside>
      </div>

      <section className="fleet-panel dash-panel-card">
        <div className="fleet-panel-head">
          <div className="fleet-panel-title-row">
            <div>
              <h2 className="fleet-panel-title">Providers</h2>
              <p className="fleet-panel-sub muted">
                {providers.length === 0
                  ? 'No hypervisors connected'
                  : `${providersOnline} of ${providers.length} online`}
              </p>
            </div>
            <Link to="/providers" className="section-link">
              All providers
            </Link>
          </div>
        </div>
        {providers.length === 0 ? (
          <div className="fleet-empty dash-empty-rich">
            <span className="dash-empty-icon" aria-hidden>
              <Icon name="providers" size={22} />
            </span>
            <p>Connect Proxmox, vSphere, Nutanix, or Pertisk VMs to start provisioning.</p>
            <div className="dash-empty-actions">
              <Link className="btn btn-icon" to="/providers">
                <Icon name="plus" size={16} /> Connect provider
              </Link>
            </div>
          </div>
        ) : (
          <div className="health-grid">
            {displayProviders.map((s) => {
              const avail = s.availability || 'unknown'
              const tone = availTone(avail)
              const label =
                avail === 'online' ? 'Online' : avail === 'offline' ? 'Offline' : 'Unknown'
              const cpu = metricPercent(s.cpu)
              return (
                <button
                  key={s.provider_id}
                  type="button"
                  className="provider-health"
                  onClick={() => nav(`/providers/${s.provider_id}`)}
                >
                  <div className="provider-health-top">
                    <span className="provider-health-kind">{formatProviderKind(s.kind)}</span>
                    <span className={tone === 'ok' ? 'status-dot' : 'warning-dot'} />
                  </div>
                  <h3>{s.provider_name}</h3>
                  <div className="health-values">
                    <span>
                      CPU <b>{cpu == null ? '—' : cpu}<small>%</small></b>
                    </span>
                    <span>
                      Node <b>{s.node || '—'}</b>
                    </span>
                  </div>
                  <div className={`uptime-strip${tone === 'ok' ? '' : ' degraded'}`} aria-hidden>
                    {Array.from({ length: 28 }, (_, i) => (
                      <i key={i} />
                    ))}
                  </div>
                  <div className="health-caption">
                    <span>{providerKindGlyph(s.kind)} · {formatMetric(s.memory)}</span>
                    <span className={tone === 'ok' ? 'text-success' : 'text-warning'}>{label}</span>
                  </div>
                </button>
              )
            })}
          </div>
        )}
      </section>

      <ActivityLog />
    </div>
  )
}
