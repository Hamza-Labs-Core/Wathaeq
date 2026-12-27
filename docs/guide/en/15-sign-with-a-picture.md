# Sign with a picture

Put a picture of your signature on a page: drawn, typed, or from an image file. **It is a picture, not a digital signature.** It does not prove who signed, or that the file did not change afterwards.

## Add your signature

1. Press <kbd>Ctrl+K</kbd> and run **Sign with a picture of your signature**, or click **Signature** in the toolbar.
2. Choose **Draw**, **Type** or **Picture**. Choose black or blue for a drawn or typed signature. **Clear** starts again.
3. Click **Add to the page**.

A picture can be a PNG, JPEG, WebP or TIFF file. If the handwriting font lacks a letter of a typed name, the panel names that letter. Draw the signature then.

## Place it

- Drag the signature to move it, and drag a corner to resize it.
- With the keyboard, the arrow keys move the selected signature.
- Click <kbd>Delete</kbd> to remove it. **Undo** and **Redo** work as usual.

## Keep it for next time

Turn on **Keep it for next time, only on this computer** to find the same signature the next time. It is off until you choose it. The picture is stored on this computer and is not sent anywhere. Turn it off to remove the stored picture.

## Save

The signature is saved with your other changes. See [Save](10-save.md).

## Sign or check with a certificate

Open a saved, unencrypted PDF. In **Signatures**, choose **Check offline** for the byte range, SHA-256 digest, RSA or P-256 signature and current certificate dates. Choose **Check with CA bundle** and select a PEM file of roots you trust to check the chain too. Trust applies to this check only. Compare the subject, issuer and serial with the expected signer. A signature on an earlier revision does not cover later edits. Weak SHA-1 signatures are reported without verification. Trusted signing time and revocation (OCSP or CRL) are not checked.

To sign, enter an optional reason and location. Select **Stamp first page** for a visible label at the upper left, or leave it off for a blank appearance. Choose **Sign a copy with PEM**, select the signer certificate followed by any intermediate certificates in one PEM file, then the matching unencrypted PKCS#8 PEM private key. Protect that file from other users. Choose a new output name. Open the copy to check it. If you edited the document, save and reopen it before signing.

From a terminal use `wathaeq verify-cert input.pdf --ca roots.pem` or `wathaeq sign-cert input.pdf --cert chain.pem --key private.pem --output signed.pdf --visible --reason Review --location Office`. Omit `--ca` to check without trusted roots.
