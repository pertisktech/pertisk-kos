import { useCallback, useEffect, useMemo, useState } from 'react'
import { useNavigate, useSearchParams } from 'react-router-dom'
import { api } from '../api'
import { Icon } from '../components/Icons'
import PageHeader from '../components/PageHeader'
import StatCard from '../components/StatCard'
import { NodeStatusBadges } from '../components/NodeStatusBadges'
import { useMgmtRefresh } from '../hooks/useMgmtEvents'

export default function Machines() {
  const nav = useNavigate()
  const [params, setParams] = useSearchParams()
  const [list, setList] = useState([])
  const [error, setError] = useState('')
  const [q, setQ] = useState(() => params.get('q') || '')

  const load = useCallback(() => {
    api('/machines')
      .then((rows) => setList(Array.isArray(rows) ? rows : []))
      .catch((e) => setError(e.message || 'failed to load machines'))
  }, [])

  useEffect(() => {
    load()
  }, [load])

  useMgmtRefresh(load)

  useEffect(() => {
    const next = params.get('q') || ''
    setQ((prev) => (prev === next ? prev : next))
  }, [params])

  const filtered = useMemo(() => {
    const needle = q.trim().toLowerCase()
    if (!needle) return list
    return list.filter((m) => {
      const hay = [
        m.name,
        m.role,
        m.status,
        m.availability,
        m.ip,
        m.ip6,
        m.cluster_name,
        m.provider_name,
        m.k8s_version,
        m.os_version,
        m.source,
      ]
        .filter(Boolean)
        .join(' ')
        .toLowerCase()
      return hay.includes(needle)
    })
  }, [list, q])

  const online = list.filter((m) => m.availability === 'online').length
  const offline = list.filter((m) => m.availability === 'offline').length

  return (
    <div className="dash-page dash-page-vela">
      <PageHeader
        title="Machines"
        description="Individual nodes running the immutable Pertisk node OS."
        actions={
          <button type="button" className="secondary btn-icon" onClick={load}>
            <Icon name="refresh" size={16} /> Refresh
          </button>
        }
      />
      {error && <div className="error">{error}</div>}
      <section className="stat-grid stat-grid-3">
        <StatCard icon="machines" tone="violet" label="Machines" value={list.length} hint="Registered nodes" />
        <StatCard
          icon="check"
          tone="cyan"
          label="Online"
          value={online}
          delta={list.length ? 'Reachable' : undefined}
          deltaTone="good"
        />
        <StatCard
          icon="alert"
          tone="amber"
          label="Offline"
          value={offline}
          valueTone={offline > 0 ? 'warn' : undefined}
          delta={offline > 0 ? 'Needs review' : 'All clear'}
          deltaTone={offline > 0 ? 'bad' : 'good'}
        />
      </section>
      <section className="fleet-panel">
        <div className="fleet-panel-head">
          <div className="fleet-panel-title-row">
            <div>
              <h2 className="fleet-panel-title">All machines</h2>
              <p className="fleet-panel-sub muted">{filtered.length} shown · {list.length} total</p>
            </div>
          </div>
          <div className="fleet-filter">
            <Icon name="search" size={14} />
            <input
              type="search"
              value={q}
              onChange={(e) => {
                const next = e.target.value
                setQ(next)
                const sp = new URLSearchParams(params)
                if (next) sp.set('q', next)
                else sp.delete('q')
                setParams(sp, { replace: true })
              }}
              placeholder="Filter name, cluster, IP…"
              aria-label="Filter machines"
            />
          </div>
        </div>
      <div className="table-shell">
        <table>
          <thead>
            <tr>
              <th>Hostname</th>
              <th>Cluster</th>
              <th>Role</th>
              <th>Source</th>
              <th>Status</th>
              <th>K8s</th>
              <th>OS</th>
              <th>AK</th>
            </tr>
          </thead>
          <tbody>
            {filtered.map((m) => {
              const to = `/clusters/${m.cluster_id}/nodes/${m.id}`
              const control = m.role === 'controlplane' || m.role === 'control-plane'
              return (
                <tr
                  key={m.id}
                  className="row-click"
                  tabIndex={0}
                  role="link"
                  onClick={() => nav(to)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault()
                      nav(to)
                    }
                  }}
                >
                  <td>
                    <div className="identity-cell">
                      <span className="row-click-label">{m.name}</span>
                      <span className="identity-cell-sub">{m.ip || m.ip6 || '—'}</span>
                    </div>
                  </td>
                  <td>
                    <div>{m.cluster_name}</div>
                    <div className="muted" style={{ fontSize: '0.75rem' }}>
                      {m.provider_name || '—'} · {m.cluster_status}
                    </div>
                  </td>
                  <td>
                    <span className={`tag ${control ? 'tag-accent' : 'tag-outline'}`}>
                      {control ? 'Control plane' : m.role || 'Worker'}
                    </span>
                  </td>
                  <td className="muted">
                    {m.source === 'adopted' || m.source === 'baremetal'
                      ? m.source
                      : m.vmid != null
                        ? `${m.source || 'proxmox'} #${m.vmid}`
                        : m.source || '—'}
                  </td>
                  <td>
                    <NodeStatusBadges status={m.status} availability={m.availability} />
                  </td>
                  <td>
                    <span className="tag tag-mono">{m.k8s_version || '—'}</span>
                  </td>
                  <td>
                    <span className="tag tag-mono">{m.os_version || '—'}</span>
                  </td>
                  <td>
                    <span className={`badge ${m.ak_enrolled ? 'ready' : ''}`}>
                      {m.ak_enrolled ? 'enrolled' : '—'}
                    </span>
                  </td>
                </tr>
              )
            })}
          </tbody>
        </table>
        {filtered.length === 0 && (
          <p className="muted" style={{ margin: '0.75rem 1rem' }}>
            No machines. Create a cluster to populate inventory.
          </p>
        )}
      </div>
      </section>
    </div>
  )
}
