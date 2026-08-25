# NoDrive Web

Static web interface with no build dependency. The Go server serves this directory directly when `WEB_DIR` points to it.

## Features

- Login and light/dark themes.
- Folder navigation, upload/drop, download, rename, text editing, and file previews.
- Real 0-100% upload and download progress bars.
- Multi-select with batch deletion and batch download as a single ZIP archive.
- Local SVG file-type icons (folder, Word, Excel, PowerPoint, PDF, image, code, archive, audio, video, design).
- Case-insensitive path search.
- Trash restore and permanent deletion.
- Version history and restore.
- Storage dashboard with a storage-usage bar, live/trash/version/share counts, recent activity, and share overview.
- Dedicated Settings page for password changes, login-protection (rate limit) control, appearance, session controls, and server details.
- Expiring share links with optional password and download limit; share listing and revocation.
- Responsive layout and keyboard-accessible native controls.

Run the server and open `http://localhost:1325`. No separate Node.js process is required.
