/** The URL scheme of contact links. app.config.ts registers it with the OS. */
export const CONTACT_LINK_SCHEME = "rns-contact";
/** Whether a URL uses the contact-link scheme. */
export function isContactLink(url: string): boolean {
  return url.toLowerCase().startsWith(`${CONTACT_LINK_SCHEME}:`);
}
