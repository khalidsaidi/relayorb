/** A meter's ring that an orb closes at the limit. */
export function Mark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 64 64" className={className} aria-hidden="true">
      <path d="M45.5 12.7A24 24 0 1 0 55.6 27" fill="none" stroke="currentColor" strokeWidth="11" />
      <circle cx="54" cy="14" r="8" fill="#19d3c0" />
    </svg>
  );
}
