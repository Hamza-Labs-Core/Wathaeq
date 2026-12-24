# What is not supported yet

These things do not work in this version of Wathaeq.

## The text of a page

- **Change or remove the text that is in a page.** You can [type new text on a page](13-highlights-and-notes.md#type-text-on-a-page), but the text that was there stays as it is.
- **Replace.** The search finds text. There is no Replace.
- **Totals in a form.** You can [fill in a form](14-fill-in-a-form.md), but Wathaeq does not work out its totals.
- **Drawings.** You cannot draw on a page. You can add [highlights and notes](13-highlights-and-notes.md).
- **Search in scanned pages.** A scan is a picture. Its words cannot be found or copied.

## Signatures and attached files

- **Sign with a digital certificate.** Wathaeq shows such signatures. It can only add a [picture of your signature](15-sign-with-a-picture.md).
- **Open an attached file.** You can only [save it](03-read-a-pdf.md#save-an-attached-file).

## Files

- **Files over 512 MB.** They do not open.
- **More than 20,000 pages.** Only the first 20,000 pages are shown, and you cannot save the document.
- **Save an encrypted file with its encryption.** The new file has no password, unless you [give it one](19-file-password.md). See [An encrypted file](10-save.md#an-encrypted-file).
- **The owner password of older encrypted files.** It opens them, but the limits of the author stay. Only files with AES-256 encryption tell Wathaeq that you are the owner.

## Export

- **Export to text and print layouts.** These are not in the window. They are commands for the terminal: `wathaeq export-text`, `wathaeq impose`, and others. Type `wathaeq --help` to list them.
- **Accessibility tags in a PDF.** A PDF made from the print window has none.
