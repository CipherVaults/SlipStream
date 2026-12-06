# Browser permissions

| Permission | Feature |
| --- | --- |
| `nativeMessaging` | Send user requests to the SlipStream desktop app and read transfer status. |
| `downloads` | Detect browser downloads, verify cancellation when the desktop takes ownership, and reconcile interrupted handoffs. |
| `webRequest` and HTTP/HTTPS host access | Detect inline files and media streams, and observe redirects and request context for automatic handoff, including eligible URL-encoded download forms. HTTP/HTTPS content scripts supply the in-page controls and collect links or images on request. |
| `tabs` | Associate a download or stream with its originating tab and browsing context. |
| `contextMenus` | Send a link, media, or a selection to SlipStream and refresh expired links manually. |
| `storage` | Save preferences and retain the status and handoff identifiers needed across worker restarts. The handoff journal stores browser download IDs and timing metadata. |
| `alarms` | Reconnect to the desktop and reconcile pending handoffs after worker suspension. |
| Optional `cookies` | Share destination-scoped cookies for authenticated transfers after consent in the popup. Cookie lookup uses a known browser store and applies origin, redirect, and partition rules. Private windows and private cookie stores never supply cookies. Revoking permission disables sharing. |

Turn off **Intercept downloads** and save in the popup to use manual mode. Manual context-menu actions and explicit media actions remain available. The required permissions stay installed for stream detection and for when automatic interception is enabled again. **Share cookies for authenticated downloads** starts off in either mode and can be enabled or revoked independently.

Automatic download interception requires a native host and desktop app that support the handoff reservation. After the browser confirms cancellation, SlipStream retries with the original handoff ID until ownership is resolved. If a canceled browser download needs attention, the browser keeps its download entry and SlipStream flags it in the toolbar and popup.
