# Watermark and Bates numbering

A watermark is a word or a phrase in grey across the pages. Bates numbering stamps a number at the bottom of each page, in order.

Both work on the selected pages. With nothing selected, they work on all pages.

In **Organize mode**, open the inspector with **Inspector: overlays and export**.

## Add a watermark

1. Under **Watermark**, type the text. The text is `CONFIDENTIAL` until you change it, or `سري` when Wathaeq is in Arabic. Short text is drawn large and long text is made smaller, so it spans the page.
2. Move the **Opacity** slider. It goes from 5% to 100%.
3. Choose the angle: **-45°**, **0°** or **45°**.
4. Click **Behind content** to print the watermark under the text. Click **Tile across the page** to repeat it over the whole page.
5. Click **Apply Watermark**.

The status bar says **Watermark added. Changes haven't been saved yet.** The watermark appears on the pages in the grid.

After you save, search finds the text of the watermark. Arabic text is written with a font that is saved inside the PDF, so it looks the same on every device.

## Add Bates numbers

1. Under **Bates Numbering**, type the prefix. It is `DOC-` until you change it.
2. Click **Apply Bates Stamp**.

The pages are numbered in six digits: `DOC-000001`, `DOC-000002`, and so on. The numbers always start from 1.

## Remove all watermarks and numbers

Click **Clear all added overlays**. It removes every watermark, Bates number, [page number and header](20-page-numbers-and-headers.md#page-numbers-and-headers) that you added since you opened the file. Text that is part of the page itself stays.

## Undo

Click **Undo** or press <kbd>Ctrl+Z</kbd>.

## Save

The watermark and the numbers are in the document, not in a file, until you save. See [Save](10-save.md#save).
