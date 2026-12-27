# Page languages in Wathaeq

Source is the crates.io archive of accesskit_winit 0.34.3, SHA-256
`0f40e0334712f85951a788509caa660b37a55fe92fd497efc5ce246174d74964`.
The Apache license comes from upstream commit 6d0a5fef47a2b4a4395b8689eb6db9d35874f7f8.

Only src/lib.rs changes upstream code. Slint 1.19.1 sends both initial and
incremental trees through update_if_active. The new page_language module
translates the reserved page line IDs in viewer.slint to BCP 47 tags before
the native adapter receives them. The ID contains no document text.
The workspace patch applies to desktop builds here. Other Slint hosts
embedding the viewer need their own language support.

When Slint supports accessible-language (#135), bind it to line.language
and remove the ID, patch, vendor directory and adapter-specific tests.
