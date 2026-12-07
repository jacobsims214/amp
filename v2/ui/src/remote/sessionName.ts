/**
 * The name a session is listed under (#6354): its registration label (`AMP_HARNESS_LABEL`, 12.6)
 * when it has one, else the host. A container's host is its random id, so an agent container is
 * only readable by its label; a laptop usually has no label and keeps its host name.
 */
export function sessionName(s: { label?: string | null; host: string }): string {
  return s.label?.trim() || s.host
}

/** The host to show as secondary text beside `sessionName`, or null when the name already is the host. */
export function sessionHostAside(s: { label?: string | null; host: string }): string | null {
  return s.label?.trim() && s.host && s.host !== s.label.trim() ? s.host : null
}
