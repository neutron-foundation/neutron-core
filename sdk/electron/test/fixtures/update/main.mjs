// Uses @neutron/api directly: an app that does not listen for
// 'update-ready' gets the restart prompt; one that does decides itself.
import { app } from '@neutron/api'
await app.ready()
if (process.env.LISTEN) app.on('update-ready', ({ version }) => console.error(`fixture: update-ready ${version}`))
