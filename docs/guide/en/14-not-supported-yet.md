# What is not supported yet

These things do not work in this version of Wathaeq.

## The text of a page

- **Change, add or remove the text of a page.** Wathaeq reads text and copies it. It has no tool to write on a page.
- **Replace.** The search finds text. There is no Replace.
- **Forms.** You cannot fill a form.
- **Comments and annotations.** You cannot add them.

## Signatures and attached files

- **Sign a PDF.** Wathaeq shows the signatures of a file. It cannot add one.
- **Open or save an attached file.** **Attached files** lists them only.

## Files

- **Files over 512 MB.** They do not open.
- **More than 20,000 pages.** Only the first 20,000 pages are shown.
- **An encrypted file in Incremental mode.** It is saved in Compact mode.
- **The original file.** Wathaeq never writes over the file you opened. See [Save](10-save.md#where-the-file-goes).

## Export

- **Export to text, split a file, headers and footers, and print layouts.** These are not in the window. They are commands of the terminal, for people who use one: `wathaeq export-text`, `wathaeq split`, `wathaeq header-footer`, `wathaeq impose`, and others. Type `wathaeq --help` to list them.

## Other

- **Printing.** The window has no Print command.
- **A question before closing.** Wathaeq closes even with unsaved changes. Save before you close. See [Save](10-save.md#close-the-file).
