import { Icon } from './Icons'

export default function StatCard({
  icon,
  label,
  value,
  unit,
  hint,
  hintTone,
  valueTone,
  tone = 'violet',
  delta,
  deltaTone,
}) {
  const pillTone =
    deltaTone ||
    (hintTone === 'ok' ? 'good' : hintTone === 'warn' || valueTone === 'warn' ? 'bad' : null)
  const pillText = delta || (pillTone ? hint : null)
  const caption = delta ? hint : pillTone ? null : hint

  return (
    <article className="stat-card">
      <div className="stat-card-label">
        <span>{label}</span>
        {icon ? (
          <span className={`stat-card-icon tone-${tone}`} aria-hidden>
            <Icon name={icon} size={15} />
          </span>
        ) : null}
      </div>
      <div className={`stat-card-value${valueTone === 'warn' ? ' warn' : ''}`}>
        {value}
        {unit ? <span className="stat-card-unit">{unit}</span> : null}
      </div>
      {(pillText || caption) && (
        <div className="stat-card-change">
          {pillText ? <span className={`delta-pill ${pillTone || 'good'}`}>{pillText}</span> : null}
          {caption ? <span className="stat-card-hint">{caption}</span> : null}
        </div>
      )}
    </article>
  )
}
