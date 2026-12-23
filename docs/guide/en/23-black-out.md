# Black out for good

Remove names, numbers, pictures or anything else from a PDF before you share it. What you mark is taken out of a copy of the file, and a black box is in its place. The file you opened does not change.

## Black out parts of a file

1. Press <kbd>Ctrl+K</kbd> and run **Black out for good**. The button is also in the bar that **Comments** opens.
2. Drag over the words. To mark a picture or an empty part of the page, start the drag beside the text.
3. Click **Black Out and Save a Copy**.

For `report.pdf` the new file is `report-redacted.pdf`, in the same folder. If that name is taken, it is `report-redacted-2.pdf`. It opens in a tab of its own, with a line that says what was removed.

**Look through the new file before you share it.** Send the new file, not the one you started from.

## Mark faster

- Select words first and then run the command. They are marked at once. This works for the search result that is showing too, so you need no mouse.
- To mark a name everywhere, search for it and click **Mark every search result**. The search does not find words inside pictures and scans, or a name that is written in another way.
- Click a mark to take it away. **Remove the last mark** or <kbd>Ctrl+Z</kbd> takes back the last step.
- Closing the bar keeps the marks while the file is open. When you add, remove or move pages, the marks go away.

## What is removed

- Letters that are in a mark or reach into it, also invisible ones, such as the text behind a scan.
- The marked part of a picture. A picture that Wathaeq cannot change in part is removed whole, and the line at the top says so.
- Lines and shapes. A shape that is only partly marked may be removed whole.
- Comments, links and form fields that a mark touches, with the replies and the values.
- Earlier versions of the file that were still inside it.

Wathaeq reads the marked pages again before it saves. If it cannot be sure that everything under the marks is gone, it tells you and makes no file.

## What to check yourself

- The title of the file, its outline and its attached files are not searched. A name can still be there.
- A page that has no mark stays as it is, also when the same words are on it.
- The length of a black box shows about how long the word was.

## Good to know

- The new file is not signed, because its contents differ from what was signed.
- If the file is encrypted, [give the new one a password](22-file-password.md#file-password), or turn on **Confirm saving an unencrypted Compact copy** first.
- If the author of a file limits what may be done with it, Wathaeq does not black out anything in it.
