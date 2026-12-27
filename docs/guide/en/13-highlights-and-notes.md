# Highlights and notes

Click **Comments** in the toolbar. A bar with the tools appears over the page, and the list of comments at the side.

## Mark text

1. Select the text.
2. Click **Highlight**, **Underline** or **Strikethrough**, or press <kbd>Ctrl+Shift+H</kbd>, <kbd>Ctrl+Shift+U</kbd> or <kbd>Ctrl+Shift+X</kbd>.

The text can go over several pages, up to 100 at once. **Undo** then takes all of these marks back together.

With no text selected, the tool stays on: drag over text to mark it, or drag over a picture or a scan to mark an area. The pages scroll with the mouse wheel and at the edges while you drag, and an area stays on its page. Press <kbd>Esc</kbd> to put the tool away.

## Add a note

1. Click **Note**, then click the page where the note belongs. <kbd>Ctrl+Shift+M</kbd> adds one to the page you are reading.
2. Write the note in the list at the side. It is kept as soon as you do something else.

You can add your name under the list. It is optional and is saved with each comment you make.

## Type text on a page

Use this for a line to add on the page itself, such as a date on a form without fields.

1. Click **Type text**, then click the page where the text begins.
2. Type. <kbd>Return</kbd> begins a new line. Choose a color in the bar, and the size with **Smaller text** and **Larger text**.
3. Press <kbd>Esc</kbd>, or click somewhere else. The text is now on the page.

To do this with the keyboard, press <kbd>Ctrl+K</kbd> and run **Type text on this page**. The text begins in the middle of what you see of the page.

Click the text to select it. Then you can:

- drag it, or move it with the arrow keys. With <kbd>Shift</kbd> the steps are small.
- drag a corner, or press <kbd>+</kbd> or <kbd>-</kbd>, to make the letters larger or smaller.
- double-click it, or press <kbd>Return</kbd>, to change the words.
- press <kbd>Delete</kbd> to remove it.

You can still change the text after you save the file and open it again. Arabic is written from the right. The text always uses the font of Wathaeq. If that font lacks a letter, a message names it, and your text stays open until you change it. The same happens when the text is taller than the page or longer than 32,000 characters. Pages can't be moved or deleted until then. To leave without the text, press <kbd>Esc</kbd> twice.

This text lies on top of the page. The text that was already in the file does not change.

## Draw, add shapes and stamp a page

In **Comments**, open **Draw and stamp**. Pick a color in the bar. For a pen or shape, choose the width and opacity. Rectangles and ovals can also have a fill color.

- Drag the **Ink pen** to draw one stroke. Select it and press <kbd>Delete</kbd> to erase the stroke. Use **Undo** or **Redo** to reverse or restore the change.
- Drag a **Line** or **Arrow** from its start to its end. For a **Rectangle** or **Oval**, drag between opposite corners.
- Choose **Callout**, enter the text and click the page. Drag to set the box width. The bent leader moves with the box.
- Choose **Stamp** and pick Approved, Draft, Confidential, Final, Reviewed or Void in the language of the window. Choose **Custom text** for your own Arabic or English label. Click to place it.

With the keyboard, use <kbd>Tab</kbd> to reach the controls. Choose **Place at center** or, for the pen, **Draw with keys**. Draw with the arrow keys and press <kbd>Enter</kbd> to finish or <kbd>Esc</kbd> to cancel. Once placed, move the mark with the arrow keys, hold <kbd>Shift</kbd> for smaller steps and resize with <kbd>+</kbd> or <kbd>-</kbd>. Press <kbd>Enter</kbd> to edit a callout or stamp. Save the PDF to share the marks and their embedded appearances.

## Change or delete a comment

- Click a comment on the page or in the list to select it.
- Click a color to change it.
- Click <kbd>Delete</kbd> to remove it. Replies to it go with it, and the line at the bottom says so.
- **Undo** and **Redo** take back one change at a time.

## Reply to a comment

1. Select the comment and click **Reply**.
2. Write the reply and click **Add the reply**. It is also kept when you do something else. Press <kbd>Esc</kbd> to leave it.

Replies stand under their comment in the list, with your name if you gave one. They are not drawn on the page.

## Say what was decided

Select a comment and click **Accepted**, **Rejected**, **Completed** or **Canceled**. The list shows the decision, and your name if you gave one. Click the same button again to take it back. An earlier decision of someone else then shows again. If someone else made the same decision, the first click records yours.

Replies and decisions are saved as the PDF standard describes, so other PDF apps can show them.

## Comments from other apps

The list also shows comments made in other apps. Some of them can only be edited in the app that made them, and a locked comment cannot be changed. You can still reply to it.

## Signed and protected files

- If a file is signed or certified, a bar says what a comment would break before anything changes. Click **Continue** to go on, or **Cancel**.
- If the author does not allow comments, Wathaeq says so and changes nothing.

## Save

Comments are saved the same way as other changes. See [Save](10-save.md). Other PDF readers show them too.

## Edit page content

On the page you want, press <kbd>Ctrl+K</kbd> and run **Edit page content**. Use <kbd>Tab</kbd> to reach **Next item**. Items follow the order in which the PDF draws them. The panel gives the item number and the total.

- For text, edit the whole field and press <kbd>Enter</kbd>. Arabic letters join automatically. The panel tells you when a substitute font was used. Check that longer text fits.
- For a picture, choose **Replace picture** and select a PNG, JPEG, WebP or TIFF. The new picture fills the old frame. To move it, enter two percentages separated by a space and press <kbd>Enter</kbd>. For example, `10 -5` moves it right by a tenth of its width and down by a twentieth of its height along the picture’s axes.
- **Remove** takes this occurrence off the page. Press <kbd>Esc</kbd> to close, check the result, then undo or save. For confidential information use [Black out](20-black-out.md). Removing an item can leave the original data in the file.

The editor lists simple, separate text runs and individual picture references. It skips complex fonts and layouts, pictures inside groups and text within scans.

## Find and share comments

Open **Comments** and use <kbd>Tab</kbd> to reach **Find text or author**. Use @ before a name to search authors only, or enter part of a comment, then choose a kind. Use the arrow keys and <kbd>Enter</kbd> to sort by page, author, kind or newest first. Clear the search and choose **All kinds** to restore the list.

- **Save summary** writes the visible list in its current order to an HTML file. Open it in a browser to print it. Check names and text before sharing.
- **Export comments** saves visible top-level notes, highlights, underlines and strikethroughs. Keep .xfdf for Acrobat or change the ending to .fdf for basic FDF files. Replies, review decisions, text boxes, signatures and drawings are not transferred. Use the summary to read replies.
- Open another copy with the same page order and choose **Import comments**. Clear filters to review the result. Matching comments are skipped. Undo reverses the batch. Save the PDF to keep the changes.

The list shows up to 5,000 comments. Import accepts files up to 16 MiB.
