# SlipStream design system

SlipStream is a native Windows app with two themes: Soft Graphite and Porcelain. The browser extension uses the same palette and typography roles. Keep surfaces quiet, use blue for actions and selection, and pair status colors with text.

## Typography

- Use Segoe UI Variable when installed, with Segoe UI as a fallback, for controls, headings, names, and messages. Use Consolas for numeric measurements and technical strings, not for filenames.
- Main hierarchy: 21 px screen titles, 18 px section headings, 13 px body and control text, 12 px captions, and 11 px short labels. Use semibold to distinguish names and labels; avoid tiny, low-contrast captions.
- Left-align labels and prose. Right-align numeric table values and their headings. Put a numeric column's sort indicator before the heading so the right edge stays fixed.
- Make filenames the primary line. Use ellipses for long names in lists and wrap them in details where there is room.

## Layout

- The main window keeps the sidebar, transfer workspace, and inspector. Use cards for scanning and a 38 px row rhythm in Table view. On a narrow workspace, the table scrolls horizontally instead of squeezing its fixed columns.
- Treat the inspector and floating window as details views. Keep related measurements together and separate the filename, status, and source.
- Dialogs use the same heading and control scale. Keep the action nearest its inputs and give errors and empty states their own line. Link Grabber exposes the actual scan-depth limit and separates results from queue actions.
- The extension popup uses a stable reading order: connection, throughput, transfers, actions, and settings. It uses tabular figures and lets secondary text wrap.

## Icons

The download-and-stream mark in [`mark.svg`](../apps/desktop/icons/mark.svg) is the source for the desktop PNG, multi-size Windows ICO, and browser icon set. Action icons share a 24 px view box with rounded strokes. Pair icons with text on principal actions such as Add Download and Link Grabber.

## Implementation and review

Desktop tokens live in [`tokens.slint`](../apps/desktop/ui/tokens.slint); browser tokens live in [`theme.css`](../extensions/browser/src/shared/theme.css). Review light and dark themes, long names, empty and failed states, the narrowest window, and 100/125/150% Windows scaling. Verify keyboard focus and that layout work does not change download behavior.
