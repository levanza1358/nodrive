const line = (body: string) =>
  `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${body}</svg>`;
const solid = (body: string) => `<svg viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">${body}</svg>`;

export const icons = {
  overview: solid(
    `<rect x="1" y="1" width="6" height="6" rx="1.2"/><rect x="9" y="1" width="6" height="6" rx="1.2"/><rect x="1" y="9" width="6" height="6" rx="1.2"/><rect x="9" y="9" width="6" height="6" rx="1.2"/>`,
  ),
  activity: line(`<path d="M4.5 13.2V3.4m0 0L2.1 5.8M4.5 3.4l2.4 2.4"/><path d="M11.5 2.8v9.8m0 0 2.4-2.4m-2.4 2.4-2.4-2.4"/>`),
  settings: line(
    `<circle cx="8" cy="8" r="2.6"/><path d="M8 1.5v2M8 12.5v2M1.5 8h2M12.5 8h2M3.4 3.4l1.4 1.4M11.2 11.2l1.4 1.4M12.6 3.4l-1.4 1.4M4.8 11.2l-1.4 1.4"/>`,
  ),
  folder: solid(`<path d="M1 4a2 2 0 0 1 2-2h3l1.5 2H13a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2H3a2 2 0 0 1-2-2Z"/>`),
  trash: line(
    `<path d="M2.8 4.4h10.4"/><path d="M6.4 4.4V2.9h3.2v1.5"/><path d="M4.4 4.4l.5 7.4a1.6 1.6 0 0 0 1.6 1.5h3a1.6 1.6 0 0 0 1.6-1.5l.5-7.4"/><path d="M6.7 7v3.9M9.3 7v3.9"/>`,
  ),
  link: line(`<path d="M6.4 9.6 9.6 6.4"/><path d="M7.1 4.8 8.5 3.4a2.9 2.9 0 0 1 4.1 4.1l-1.4 1.4"/><path d="M8.9 11.2l-1.4 1.4a2.9 2.9 0 0 1-4.1-4.1l1.4-1.4"/>`),
  log: line(`<path d="M2.7 4.4h10.6M2.7 8h10.6M2.7 11.6h7.1"/>`),
  clock: line(`<circle cx="8" cy="8" r="6.4"/><path d="M8 4.4V8l2.5 1.7"/>`),
  moon: line(`<path d="M13.4 9.6A5.7 5.7 0 0 1 6.4 2.6 5.7 5.7 0 1 0 13.4 9.6Z"/>`),
  sun: line(`<circle cx="8" cy="8" r="3.1"/><path d="M8 1.3v1.6M8 13.1v1.6M1.3 8h1.6M13.1 8h1.6M3.5 3.5l1.1 1.1M11.4 11.4l1.1 1.1M12.5 3.5l-1.1 1.1M4.6 11.4l-1.1 1.1"/>`),
  play: solid(`<path d="M4.6 2.7 13 8l-8.4 5.3Z"/>`),
  pause: solid(`<rect x="4" y="2.8" width="2.8" height="10.4" rx="1"/><rect x="9.2" y="2.8" width="2.8" height="10.4" rx="1"/>`),
  check: line(`<path d="m3 8.4 3.2 3.3L13 4.9"/>`),
  alert: line(`<path d="M8 2.3 14.7 13.7H1.3Z"/><path d="M8 6.3v3.1M8 11.8h.01"/>`),
  info: line(`<circle cx="8" cy="8" r="6.4"/><path d="M8 7.3v4M8 4.7h.01"/>`),
  upload: line(`<path d="M8 12.9V3.3"/><path d="M4.3 7 8 3.3 11.7 7"/>`),
  download: line(`<path d="M8 3.1v9.6"/><path d="M4.3 9 8 12.7 11.7 9"/>`),
  close: line(`<path d="M4.2 4.2l7.6 7.6M11.8 4.2l-7.6 7.6"/>`),
  chevron: line(`<path d="m6.2 3.6 4.4 4.4-4.4 4.4"/>`),
  dot: solid(`<circle cx="8" cy="8" r="2.6"/>`),
  eye: line(`<path d="M1.4 8S3.9 3.6 8 3.6 14.6 8 14.6 8 12.1 12.4 8 12.4 1.4 8 1.4 8Z"/><circle cx="8" cy="8" r="2.1"/>`),
  eyeOff: line(`<path d="M3.1 4.7C1.9 5.9 1.4 8 1.4 8s2.5 4.4 6.6 4.4c1.1 0 2-.2 2.8-.6M6.2 3.9c.6-.2 1.2-.3 1.8-.3 4.1 0 6.6 4.4 6.6 4.4s-.7 1.2-1.9 2.4"/><path d="M6.5 6.5a2.1 2.1 0 0 0 3 3"/><path d="m2.4 2.4 11.2 11.2"/>`),
} as const;

export type IconName = keyof typeof icons;
export const icon = (name: IconName) => icons[name];
