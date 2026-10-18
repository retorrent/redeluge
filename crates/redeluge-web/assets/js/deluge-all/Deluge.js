/**
 * Deluge.js
 *
 * Copyright (c) Damien Churchill 2009-2010 <damoxc@gmail.com>
 *
 * This file is part of Deluge and is licensed under GNU General Public License 3.0, or later, with
 * the additional special exception to link portions of this program with the OpenSSL library.
 * See LICENSE for more details.
 */

// Setup the state manager
Ext.state.Manager.setProvider(
    new Ext.state.CookieProvider({
        /**
         * By default, cookies will expire after 7 days. Provide
         * an expiry date 10 years in the future to approximate
         * a cookie that does not expire.
         */
        expires: new Date(
            new Date().getTime() + 1000 * 60 * 60 * 24 * 365 * 10
        ),
    })
);

// Add some additional functions to ext and setup some of the
// configurable parameters
Ext.apply(Ext, {
    isObjectEmpty: function (obj) {
        for (var i in obj) {
            return false;
        }
        return true;
    },

    // Both ways. It only walked the first object's keys, so `{}` equalled
    // `{state: 'Paused'}`: going back to All from a filter looked like no
    // change at all, and the list was patched rather than replaced.
    areObjectsEqual: function (obj1, obj2) {
        if (!obj1 || !obj2) return false;
        for (var i in obj1) {
            if (obj1[i] != obj2[i]) return false;
        }
        for (var j in obj2) {
            if (!(j in obj1)) return false;
        }
        return true;
    },

    keys: function (obj) {
        var keys = [];
        for (var i in obj)
            if (obj.hasOwnProperty(i)) {
                keys.push(i);
            }
        return keys;
    },

    values: function (obj) {
        var values = [];
        for (var i in obj) {
            if (obj.hasOwnProperty(i)) {
                values.push(obj[i]);
            }
        }
        return values;
    },

    splat: function (obj) {
        var type = Ext.type(obj);
        return type ? (type != 'array' ? [obj] : obj) : [];
    },
});
Ext.getKeys = Ext.keys;
Ext.BLANK_IMAGE_URL = deluge.config.base + 'images/s.gif';
Ext.USE_NATIVE_JSON = true;

// Create the Deluge namespace
Ext.apply(Deluge, {
    // private
    progressTpl:
        '<div class="x-progress-wrap x-progress-renderered">' +
        '<div class="x-progress-inner">' +
        '<div style="width: {2}px" class="x-progress-bar">' +
        '<div style="z-index: 99; width: {3}px" class="x-progress-text">' +
        '<div style="width: {1}px;">{0}</div>' +
        '</div>' +
        '</div>' +
        '<div class="x-progress-text x-progress-text-back">' +
        '<div style="width: {1}px;">{0}</div>' +
        '</div>' +
        '</div>' +
        '</div>',

    /**
     * A number out of a form field, or the fallback when the field is empty.
     *
     * `parseInt('')` is `NaN`, and `NaN` serialises to `null`, so a blank
     * field wrote a null into the configuration and the daemon threw the whole
     * dictionary away as malformed.
     *
     * @param {String} value The field's value
     * @param {Number} fallback What the setting defaults to
     */
    number: function (value, fallback) {
        var parsed = Number(value);
        return value === '' || value === null || isNaN(parsed) ? fallback : parsed;
    },

    /**
     * How wide the cell a renderer is drawing into will be, in pixels.
     *
     * A grid renderer is called with `this` unbound unless the column sets a
     * scope, so reading `this.width` there gets `undefined` and every pixel
     * computed from it becomes `NaN`. The width the grid actually used is in
     * the metadata object it passes as the second argument, as a style string
     * like `width:150px;`. This reads that, and falls back rather than
     * throwing when the column has no width of its own.
     *
     * @param {Object} meta The metadata object passed to the renderer
     * @param {Number} fallback What to return when the style says nothing
     */
    columnWidth: function (meta, fallback) {
        var style = meta && meta.style;
        var match = style ? String(style).match(/width\s*:\s*(\d+)/) : null;
        return match ? parseInt(match[1], 10) : fallback;
    },

    /**
     * A method to create a progress bar that can be used by renderers
     * to display a bar within a grid or tree.
     * @param {Number} progress The bars progress
     * @param {Number} width The width of the bar
     * @param {String} text The text to display on the bar
     * @param {Number} modified Amount to subtract from the width allowing for fixes
     */
    progressBar: function (progress, width, text, modifier) {
        modifier = Ext.value(modifier, 10);
        var progressWidth = ((width / 100.0) * progress).toFixed(0);
        var barWidth = progressWidth - 1;
        var textWidth =
            progressWidth - modifier > 0 ? progressWidth - modifier : 0;
        return String.format(
            Deluge.progressTpl,
            text,
            width,
            barWidth,
            textWidth
        );
    },
});

// Hinting for gettext_gen.py
// _('Skip')
// _('Low')
// _('Normal')
// _('High')
// _('Mixed')
FILE_PRIORITY = {
    0: 'Skip',
    1: 'Low',
    2: 'Low',
    3: 'Low',
    4: 'Normal',
    5: 'High',
    6: 'High',
    7: 'High',
    9: 'Mixed',
    Skip: 0,
    Low: 1,
    Normal: 4,
    High: 7,
    Mixed: 9,
};

FILE_PRIORITY_CSS = {
    0: 'x-no-download',
    1: 'x-low-download',
    2: 'x-low-download',
    3: 'x-low-download',
    4: 'x-normal-download',
    5: 'x-high-download',
    6: 'x-high-download',
    7: 'x-high-download',
    9: 'x-mixed-download',
};

/**
 * How a torrent's archive state is drawn, in one place so the progress bar,
 * the icon and the Archive column can never say two different things.
 *
 * `label` replaces the state word in the progress bar, `icon` the state icon,
 * `column` is the Archive column; each is null when the torrent's own state
 * says it better. Only how it is drawn: the daemon's `state` stays `Seeding`,
 * `Paused` or `Moving`, which is what every client and *arr understands.
 */
Deluge.archiveView = function (data) {
    var archive = data['archive_state'];
    var state = data['state'];
    switch (archive) {
        case 'offline':
            return { label: _('Remote Error'), icon: 'remoteerror', column: _('Offline') };
        case 'sync_error':
            return { label: _('Sync Error'), icon: 'remoteerror', column: _('Sync error') };
        case 'archiving':
            return { label: _('Moving to archive'), icon: 'moving', column: _('Moving in') };
        case 'syncing':
            // Paused while rclone sends it, so the state word would say
            // Paused: what matters is that it is uploading.
            return { label: _('Uploading'), icon: 'remoteupload', column: _('Uploading') };
        case 'archived':
            if (state === 'Moving') {
                return { label: _('Leaving archive'), icon: 'moving', column: _('Moving out') };
            }
            if (state === 'Seeding') {
                return { label: _('Remote Seed'), icon: 'remoteseed', column: _('Archived') };
            }
            return { label: null, icon: null, column: _('Archived') };
        default:
            return { label: null, icon: null, column: null };
    }
};

/** The progress bar's word for the archive state, or null. */
Deluge.archiveLabel = function (data) {
    return Deluge.archiveView(data).label;
};

/**
 * Where a torrent's files are, in words: the archive target's name when they
 * are on one, the folder otherwise. `path` is the folder as the daemon has it.
 */
Deluge.locationText = function (data, path) {
    var target = data['archive_target'];
    if (!target) return path || '';
    var where = {
        archiving: _('moving to {0}'),
        syncing: _('{0}, uploading'),
        sync_error: _('{0} (archive, upload failed)'),
        archived: _('{0} (archive)'),
        offline: _('{0} (archive, offline)'),
    }[data['archive_state']] || _('{0} (archive)');
    return String.format(where, target) + (path ? ' — ' + path : '');
};
