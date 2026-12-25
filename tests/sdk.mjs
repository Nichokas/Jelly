import assert from 'node:assert/strict';
import { Jellyfin } from '@jellyfin/sdk';
import { getAuthenticationApi } from '@jellyfin/sdk/lib/utils/api/authentication-api.js';
import { getSystemApi } from '@jellyfin/sdk/lib/utils/api/system-api.js';
import { getLibraryApi } from '@jellyfin/sdk/lib/utils/api/library-api.js';
import { getMediaInfoApi } from '@jellyfin/sdk/lib/utils/api/media-info-api.js';
import { getSessionApi } from '@jellyfin/sdk/lib/utils/api/session-api.js';
import { getShowApi } from '@jellyfin/sdk/lib/utils/api/show-api.js';
import { getSearchApi } from '@jellyfin/sdk/lib/utils/api/search-api.js';
import { getUserViewApi } from '@jellyfin/sdk/lib/utils/api/user-view-api.js';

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
// Jellyfin 12.4 restricts /Library/MediaFolders to administrators; clients use /UserViews.
const folders = await getUserViewApi(api).getUserViews({ userId: auth.data.User.Id });
let itemId;
if (process.argv[3] === 'tv') {
    const parentId = folders.data.Items.find(view => view.CollectionType === 'tvshows').Id;
    const results = await getSearchApi(api).getSearchHints({ parentId, searchTerm: 'pilots', includeItemTypes: ['Series'] });
    const seriesId = results.data.SearchHints[0].ItemId;
    const shows = getShowApi(api);
    const seasons = await shows.getSeasons({ seriesId, isSpecialSeason: false });
    const seasonId = seasons.data.Items[0].Id;
    const episodes = await shows.getEpisodes({ seriesId, seasonId, fields: ['MediaSources', 'MediaStreams'] });
    assert.deepEqual(episodes.data.Items.map(item => item.IndexNumber), [1, 2, 10]);
    itemId = episodes.data.Items[0].Id;
    assert.equal(episodes.data.Items[0].MediaSources[0].Id, itemId);
} else {
    assert.equal(folders.data.TotalRecordCount, 2);
    const movies = await library.getItems({ includeItemTypes: ['Movie'], recursive: true });
    assert.equal(movies.data.TotalRecordCount, 1);
    itemId = movies.data.Items[0].Id;
}
const playback = await getMediaInfoApi(api).getPlaybackInfo({ itemId });
assert.equal(playback.data.MediaSources[0].Id, itemId);
await getSessionApi(api).reportSessionEnded();
console.log('PASS: Jellyfin SDK authentication, folders, playback info and logout for', process.argv[3] || 'movies');
