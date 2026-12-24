---
name: atom-frontend
description: Distinctive, polished web UI. For pages, components, styling, layout and motion.
---

# Interfaces with a point of view

The aim is a page that looks designed for this product, works for everyone, and has no unfinished corner. Generic is the failure to avoid.

## 1. Decide before you code

Existing project: read its tokens, components and one finished page, then follow them. Consistency beats your taste. Skip to section 3.

New design: write these down in a few lines, then stick to them.

- **Who and what for.** The one thing a visitor should do or understand here.
- **Direction.** One concrete idea taken from the subject itself (a field notebook, a departure board, a lab instrument), not a mood word such as "modern" or "clean".
- **Type.** One family with character for headings, one that reads well for text. Two at most.
- **Colour.** A tinted neutral scale, one accent, and success/warning/error. The accent marks what matters, so use it rarely.
- **One memorable thing.** A single bold move in layout, type or motion. Keep everything else quiet.

## 2. Looks that say "nobody chose this"

Do not reach for these unless the brief asks:

- purple-to-blue gradients, glowing blobs, gradient text, glass panels
- a centred hero with a pill badge above it, two buttons below, then three equal icon cards
- everything in rounded cards with the same shadow; cards inside cards
- a coloured stripe on the left edge of a box
- emoji as icons, or an icon beside every heading
- small uppercase tracked labels over every section
- invented numbers, testimonials, logos or customers
- cream paper with a serif and terracotta, or near-black with one neon accent, picked by reflex

## 3. Layout and type

- Use CSS variables for colour, spacing, radius and type. No loose values in components.
- Space on one scale (4, 8, 12, 16, 24, 32, 48, 64, 96). Put related things close and unrelated things far apart: vary the gaps, because equal gaps everywhere look like a template.
- Body text 16px or more, line height 1.5 to 1.7, lines of 45 to 75 characters. Headings tighter, 1.05 to 1.25. Use `text-wrap: balance` on headings.
- Make hierarchy visible with a real jump in size or weight, not one step.
- Use grid for pages and flex for rows. Use `gap`, not margins between siblings. Give flex and grid children `min-width: 0` so long text cannot overflow.
- Line up numbers in tables with `font-variant-numeric: tabular-nums`.
- Dark mode is its own palette: lighter surfaces for height, softer text than pure white, less saturated accents.

## 4. Every state

Each interactive element needs: default, hover, `:focus-visible`, active, disabled, and loading if it waits. Each view that shows data needs: loading, empty (say what goes here and how to add it), error (say what happened and offer a retry), and full with long real content.

Test with a very long name, an empty list, one item, and hundreds.

## 5. Accessible by default

- Real elements: `button` for actions, `a` for navigation, `label` for each field, headings in order, one `main`.
- Contrast of at least 4.5:1 for text, 3:1 for large text and control edges. Never signal with colour alone.
- All of it works by keyboard, in a sensible order, with a visible focus ring. Dialogs trap focus, close on Escape and give focus back.
- Touch targets of 44px or more on phones. Inputs at 16px or more, or iOS zooms in.
- `alt` text for images that mean something, `alt=""` for decoration, an accessible name for icon buttons.

## 6. Motion

- Motion explains a change or gives feedback. Animate `transform` and `opacity`, 120 to 250ms for controls and up to 500ms for large moves, easing out.
- One well-timed entrance beats an effect on each scroll. Content must be visible without JavaScript or animation.
- Respect `prefers-reduced-motion`.

## 7. Words

Write the real copy. Buttons name the result: "Save changes", not "Submit". Use sentence case. Errors say what to do next. No lorem ipsum, no slogans that fit any product.

## 8. Fast

Set `width` and `height` on images, lazy-load those below the fold, preload the main font with `font-display: swap`, and avoid layout shift. Do not add a library for what CSS does.

## 9. Look at it

Code that compiles is not a finished design. Render it at 1280x800 and 390x844 and look at both images:

1. Is anything cut off, overlapping, misaligned, or scrolling sideways?
2. Does the eye land on the most important thing first?
3. Does anything from section 2 show up?
4. Take away one decoration. Is it better? Then leave it out.

Fix what you find and look again. Then try the interactions: click, type, tab through, submit empty.
