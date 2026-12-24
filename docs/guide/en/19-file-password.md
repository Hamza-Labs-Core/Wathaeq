# File password

Give the file you save a password. Without it nobody can open the file, in Wathaeq or in another PDF app.

## Save with a password

1. Click the shield in the toolbar, then **File password**. Or press <kbd>Ctrl+K</kbd> and run **File password**.
2. Type the password twice under **Password to open the file**.
3. Click **Save with a password**.

The new file goes where [Save](10-save.md#where-the-file-goes) puts it. **The file you opened has no password.** Neither has a copy you saved on an earlier day, such as `report-edited.pdf`. If they are private, delete them or keep them in a safe place.

As long as the file stays open in the window, every later save has the same password.

**Wathaeq does not keep the password.** If you forget it, nobody can open the file, and we cannot help. Don't send the password in the same message as the file.

If a note says that some other apps may not open the file with your password, choose another one: only Arabic letters, or only Latin letters and digits. The note appears for an Arabic password that ends in a digit or a sign, or that has Latin letters in it. Wathaeq itself opens the file.

## Limit what people may do

Take a tick away under **People who open it may**:

- **Print**
- **Copy text and pictures**
- **Change the pages and what is on them**
- **Add comments and fill in forms**

Two more fields appear. Type another password there. With that password a PDF app can lift the limits. To let everyone open the file, but with limits, leave the password for opening empty. If the file already has a password for opening, type it again, or remove it first.

The limits are a request to the app that opens the file, and some apps don't follow them. Only the password for opening keeps people out.

## Take the password away

Open **File password** again and click **Remove the password**. The next file you save has none. A file that was saved before keeps its password.

## Good to know

- The file is encrypted with AES-256. Some old PDF apps cannot open it.
- The whole file is written anew, as with **Compact save**. A signed file loses its valid signatures, and Wathaeq asks before it saves.
- Extracted pages, split files and exported pictures have no password.
- If the author of a file limits what may be done with it, Wathaeq does not change its passwords. The same goes for limits you set yourself, after you close the file and open it again. Keep the file without limits as well.
- The limits do not bind you if Wathaeq asks for a password and you type the owner password, the one that lifts them. This works for files with AES-256 encryption, such as those from Wathaeq. In older files the limits stay, and so they do in a file that opens without a password, because Wathaeq does not ask for one there.
