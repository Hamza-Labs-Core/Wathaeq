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
- Lines and shapes. A shape that ends in a mark is removed whole, and the line at the top says so.
- What a cropped page hides beyond its edges, on the pages with a mark.
- Comments, links and form fields that a mark touches, with the replies and the values. If a field is also shown in another place, it is empty there afterwards.
- Earlier versions of the file that were still inside it.
- The title, author and other document information of the whole file, its scripts, and the names of places that links go to. The links still work.
- The reading structure of the whole file, which can repeat removed words. Screen readers can then find it harder to read the new file in order.

Wathaeq reads the marked pages again before it saves. If it cannot be sure that everything under the marks is gone, it tells you and makes no file.

## What to check yourself

- The outline of the file and its attached files are not searched. A name can still be there.
- A page that has no mark stays as it is, also when the same words are on it.
- The length of a black box shows about how long the word was. The words after it stay in place, or move by half a point at most.
- A plain surface or a line that runs through a mark and goes on beyond it stays, with the black box on top. An example is the background of a page.
- The font inside the file can still have the shapes of removed letters, but not their order.
- When a page is cropped through the middle of a picture, the hidden part of that picture stays, unless you mark it.

## Good to know

- The new file is not signed, because its contents differ from what was signed.
- If the file is encrypted, [give the new one a password](19-file-password.md), or turn on **Confirm saving an unencrypted Compact copy** first.
- If the author of a file limits what may be done with it, Wathaeq does not black out anything in it.
