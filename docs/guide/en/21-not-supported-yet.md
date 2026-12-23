# What is not supported yet

These things do not work in this version of Wathaeq.

## The text of a page

- **Change, add or remove the text of a page.** Wathaeq reads text and copies it. It has no tool to write on a page.
- **Replace.** The search finds text. There is no Replace.
<<<<<<< HEAD:docs/guide/en/14-not-supported-yet.md
- **Totals in a form.** You can [fill in a form](14-fill-in-a-form.md), but Wathaeq does not work out its totals.
- **Drawings.** You cannot draw on a page. You can add [highlights and notes](13-highlights-and-notes.md).
=======
- **Totals in a form.** You can [fill in a form](14-fill-in-a-form.md), but Wathaeq does not work out its totals.
- **Drawings.** You cannot draw on a page. You can add [highlights and notes](13-highlights-and-notes.md).
- **Remove private information for good.** Cropping only hides it. See [Crop pages](07-crop-pages.md).
>>>>>>> fix/save-as:docs/guide/en/21-not-supported-yet.md
- **Search in scanned pages.** A scan is a picture. Its words cannot be found or copied.

## Signatures and attached files

- **Sign with a digital certificate.** Wathaeq shows such signatures. It can only add a [picture of your signature](15-sign-with-a-picture.md).
- **Open or save an attached file.** **Attached files** lists them only.

## Files

- **Files over 512 MB.** They do not open.
- **More than 20,000 pages.** Only the first 20,000 pages are shown, and you cannot save the document.
- **Save an encrypted file with its encryption.** The new file has no password, unless you [give it one](19-file-password.md). See [An encrypted file](10-save.md#an-encrypted-file).

## Export

- **Export to text and print layouts.** These are not in the window. They are commands for the terminal: `wathaeq export-text`, `wathaeq impose`, and others. Type `wathaeq --help` to list them.

## Other

- **Printing.** The window has no Print command.
