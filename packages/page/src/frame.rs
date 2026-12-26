//! Host scripts of a page shown in a frame of its host (`bcode web`, the browser view).
//!
//! The page can read, replace and imitate everything here, so nothing here is a secret or a
//! check: a frame only asks its host, and the host decides.
//!
//! * `{bcodePage: 'send', payload}` proposes a message ([`BRIDGE`]). The host shows it to the
//!   reader as text ([`crate::message`]); only the reader sends it.
//! * `{bcodePage: 'link', href}` asks for a web, mail or phone link the reader clicked
//!   ([`LINKS`]). A frame cannot leave its page, so the host offers the address outside the frame.

/// Defines `window.bcode.send(value)`, which proposes `value` to the host.
///
/// Its promise tells whether the host took the proposal. Goes in front of the page's own scripts,
/// and only into pages that may run scripts.
pub const BRIDGE: &str = "(function(){'use strict';\
window.bcode=Object.freeze({send:function(value){\
var payload=JSON.stringify(value);if(payload===undefined)payload='null';\
return new Promise(function(resolve){var channel=new MessageChannel();\
channel.port1.onmessage=function(event){channel.port1.close();resolve(event.data===true);};\
window.parent.postMessage({bcodePage:'send',payload:payload},'*',[channel.port2]);});}});})();";

/// Hands clicks on web, mail and phone links to the host.
///
/// Links within the page work as usual, and others do nothing. A form no script of the page
/// handles does nothing either, except to close its dialog: the page may not send it, and trying
/// would replace the page with an error. The frame needs `allow-forms` for `submit` events. A policy that forbids page scripts admits it by its hash ([`crate::script_hash`]).
pub const LINKS: &str = "(function(){'use strict';\
addEventListener('click',function(event){\
if(event.defaultPrevented||!event.target||!event.target.closest)return;\
var link=event.target.closest('a,area');if(!link)return;\
var href=link.getAttribute('href')||link.getAttribute('xlink:href');\
if(!href||href.charAt(0)==='#')return;event.preventDefault();\
href=href.trim();if(/^(https?|mailto|tel):/i.test(href))\
window.parent.postMessage({bcodePage:'link',href:href},'*');});\
addEventListener('submit',function(event){var by=event.submitter;\
var method=by&&by.getAttribute('formmethod')||event.target.getAttribute('method')||'';\
if(method.toLowerCase()!=='dialog')event.preventDefault();});})();";
