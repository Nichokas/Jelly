import assert from 'node:assert/strict';
import { Jellyfin } from '@jellyfin/sdk';
import { getAuthenticationApi } from '@jellyfin/sdk/lib/utils/api/authentication-api.js';
import { getSystemApi } from '@jellyfin/sdk/lib/utils/api/system-api.js';
import { getLibraryApi } from '@jellyfin/sdk/lib/utils/api/library-api.js';
import { getMediaInfoApi } from '@jellyfin/sdk/lib/utils/api/media-info-api.js';
import { getSessionApi } from '@jellyfin/sdk/lib/utils/api/session-api.js';

const address = process.argv[2];
assert.match(address, /^127\.0\.0\.1:\d+$/);
const sdk = new Jellyfin({
    clientInfo: { name: 'Local compatibility test', version: '1' },
    deviceInfo: { name: 'Node', id: 'local-sdk', languages: ['en-US'] }
});
const api = sdk.createApi(`http://${address}`);
const info = await getSystemApi(api).getPublicSystemInfo();
const auth = await getAuthenticationApi(api).authenticateUserByName({
    authenticateUserByName: { Username: 'viewer', Pw: process.env.JFRS_PASSWORD }
});
assert.equal(auth.data.ServerId, info.data.Id);
assert.ok(api.accessToken);
const library = getLibraryApi(api);
const folders = await library.getMediaFolders();
assert.equal(folders.data.TotalRecordCount, 2);
const movies = await library.getItems({ includeItemTypes: ['Movie'], recursive: true });
assert.equal(movies.data.TotalRecordCount, 1);
const itemId = movies.data.Items[0].Id;
const playback = await getMediaInfoApi(api).getPlaybackInfo({ itemId });
assert.equal(playback.data.MediaSources[0].Id, itemId);
await getSessionApi(api).reportSessionEnded();
console.log('PASS: Jellyfin SDK discovery info, authentication, folders, movies, playback info, logout');
