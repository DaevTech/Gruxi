# Configuration API

The JSON API used by the admin portal is available on the same HTTPS listener. Use it to automate changes such as adding a site and attaching it to an existing listener.

| Path | Methods | Operation |
| --- | --- | --- |
| `/api/core` | `GET`, `PUT` | Read or update core settings |
| `/api/sites` | `GET`, `POST`, `PUT` | List, create, or update sites |
| `/api/sites/{id}` | `GET`, `DELETE` | Read or delete a site |
| `/api/bindings` | `GET`, `POST`, `PUT` | List, create, or update listener bindings |
| `/api/bindings/{id}` | `GET`, `DELETE` | Read or delete a binding |
| `/api/managed-systems` | `GET`, `POST`, `PUT` | List, create, or update managed PHP-CGI systems |
| `/api/managed-systems/{id}` | `GET`, `DELETE` | Read or delete a managed system |
| `/api/sites/{site_id}/bindings` | `GET` | List a site's binding IDs |
| `/api/sites/{site_id}/bindings/{binding_id}` | `PUT`, `DELETE` | Attach a site to a binding or detach it |

Sign in with `POST /login` using a JSON body containing `username` and `password`. Keep the `__Host-gruxi_admin_session` and `__Host-gruxi_admin_csrf` cookies from the response. Send the session cookie with each request and, for writes, send the CSRF cookie and its value in the `X-CSRF-Token` header.

For example, to change gzip compression, read `GET /api/core`, edit `gzip.is_enabled` in the returned JSON, and send the full object to `PUT /api/core`. For site, binding, and managed system updates, send the resource JSON with its `id` to the collection endpoint.