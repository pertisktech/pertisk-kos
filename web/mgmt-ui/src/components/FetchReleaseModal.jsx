import { useEffect, useRef, useState } from 'react'
import { api } from '../api'
import { Icon } from './Icons'
import Modal from './Modal'
import Checkbox from './Checkbox'

/**
 * Download one published release onto this mgmt host.
 * `image` / `bundle` are the initial checkboxes.
 */
export default function FetchReleaseModal({
  open,
  onClose,
  onDone,
  image = true,
  bundle = false,
}) {
  const [version, setVersion] = useState('')
  const [releases, setReleases] = useState([])
  const [repo, setRepo] = useState('')
  const [arch, setArch] = useState('amd64')
  const [wantImage, setWantImage] = useState(image)
  const [wantBundle, setWantBundle] = useState(bundle)
  const [job, setJob] = useState(null)
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const onDoneRef = useRef(onDone)
  onDoneRef.current = onDone

  useEffect(() => {
    if (!open) return undefined
    setWantImage(image)
    setWantBundle(bundle)
    setError('')
    let stop = false
    api('/releases')
      .then((res) => {
        if (stop) return
        setRepo(res?.repo || '')
        const list = Array.isArray(res?.releases) ? res.releases : []
        setReleases(list)
        setVersion((prev) => prev || list[0]?.version || '')
      })
      .catch((e) => {
        if (!stop) setError(e.message || 'could not list releases')
      })
    api('/releases/fetch')
      .then((j) => {
        if (!stop) setJob(j)
      })
      .catch(() => {})
    return () => {
      stop = true
    }
  }, [open, image, bundle])

  useEffect(() => {
    if (!open || job?.status !== 'running') return undefined
    let stop = false
    let timer
    async function tick() {
      try {
        const j = await api('/releases/fetch')
        if (stop) return
        setJob(j)
        if (j?.status === 'running') {
          timer = setTimeout(tick, 2000)
          return
        }
        setBusy(false)
        if (j?.status === 'ok') onDoneRef.current?.()
      } catch {
        if (!stop) timer = setTimeout(tick, 2000)
      }
    }
    timer = setTimeout(tick, 2000)
    return () => {
      stop = true
      clearTimeout(timer)
    }
  }, [open, job?.status])

  async function start() {
    const ver = version.trim()
    if (!ver) return
    setBusy(true)
    setError('')
    const arches = arch === 'both' ? ['amd64', 'arm64'] : [arch]
    try {
      const j = await api('/releases/fetch', {
        method: 'POST',
        body: {
          version: ver,
          arches,
          image: wantImage,
          os_bundle: wantBundle,
        },
      })
      setJob(j)
    } catch (e) {
      setBusy(false)
      setError(e.message || 'fetch failed')
    }
  }

  const running = busy || job?.status === 'running'

  return (
    <Modal
      open={open}
      title="Fetch a version"
      icon="download"
      onClose={() => onClose?.()}
    >
      <p className="muted">
        Download a published build onto this server. Type a version or pick one from
        {repo ? ` ${repo}` : ' the release list'}. A cloud image replaces the disk new clusters
        use for that arch. An OS bundle is added to the package catalog.
      </p>
      {error && <div className="error">{error}</div>}
      <div className="field">
        <label htmlFor="release-version">Version</label>
        <input
          id="release-version"
          list="release-versions"
          value={version}
          placeholder="0.3.59"
          disabled={running}
          onChange={(e) => setVersion(e.target.value)}
        />
        <datalist id="release-versions">
          {releases.map((r) => (
            <option key={r.tag || r.version} value={r.version}>
              {r.name || r.tag}
            </option>
          ))}
        </datalist>
      </div>
      <div className="field">
        <label htmlFor="release-arch">Arch</label>
        <select
          id="release-arch"
          value={arch}
          disabled={running}
          onChange={(e) => setArch(e.target.value)}
        >
          <option value="amd64">amd64</option>
          <option value="arm64">arm64</option>
          <option value="both">amd64 and arm64</option>
        </select>
      </div>
      <div className="field">
        <Checkbox
          id="release-image"
          checked={wantImage}
          disabled={running}
          onChange={setWantImage}
          label="Cloud image (qcow2)"
        />
        <Checkbox
          id="release-bundle"
          checked={wantBundle}
          disabled={running}
          onChange={setWantBundle}
          label="OS bundle (A/B upgrade)"
        />
      </div>
      {job?.message && (
        <p className={job.status === 'error' ? 'error' : 'muted'}>{job.message}</p>
      )}
      <div className="form-footer">
        <button type="button" className="secondary" onClick={onClose}>
          Close
        </button>
        <button
          type="button"
          className="btn-icon"
          disabled={running || !version.trim() || (!wantImage && !wantBundle)}
          onClick={start}
        >
          <Icon name="download" size={16} />
          {running ? 'Fetching…' : 'Fetch onto server'}
        </button>
      </div>
    </Modal>
  )
}
