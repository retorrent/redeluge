/**
 * Deluge.details.StatusTab.js
 *
 * Copyright (c) Damien Churchill 2009-2010 <damoxc@gmail.com>
 *
 * This file is part of Deluge and is licensed under GNU General Public License 3.0, or later, with
 * the additional special exception to link portions of this program with the OpenSSL library.
 * See LICENSE for more details.
 */
Ext.ns('Deluge.details');

/**
 * @class Deluge.details.StatusTab
 * @extends Ext.Panel
 */
Deluge.details.StatusTab = Ext.extend(Ext.Panel, {
    title: _('Status'),
    autoScroll: true,

    onRender: function (ct, position) {
        Deluge.details.StatusTab.superclass.onRender.call(this, ct, position);

        this.progressBar = this.add({
            xtype: 'progress',
            cls: 'x-deluge-status-progressbar',
        });

        this.status = this.add({
            cls: 'x-deluge-status',
            id: 'deluge-details-status',

            border: false,
            // Four columns of label and value side by side, kept on one row by
            // a grid in the stylesheet rather than a width forced here.
            listeners: {
                render: {
                    fn: function (panel) {
                        panel.load({
                            url: deluge.config.base + 'render/tab_status.html',
                            text: _('Loading') + '...',
                        });
                        panel
                            .getUpdater()
                            .on('update', this.onPanelUpdate, this);
                    },
                    scope: this,
                },
            },
        });
    },

    clear: function () {
        this.progressBar.updateProgress(0, ' ');
        for (var k in this.fields) {
            this.fields[k].innerHTML = '';
        }
    },

    update: function (torrentId) {
        // The fields are the template's, found when it has loaded. Before
        // then there is nothing to fill, and the next poll asks again. This
        // called a `getFields` that does not exist, which threw out of every
        // poll until the template arrived — and on every poll for good when
        // it never did.
        if (!this.fields) return;
        deluge.client.web.get_torrent_status(torrentId, Deluge.Keys.Status, {
            success: this.onRequestComplete,
            scope: this,
        });
    },

    onPanelUpdate: function (el, response) {
        this.fields = {};
        Ext.each(
            Ext.query('dd', this.status.body.dom),
            function (field) {
                this.fields[field.className] = field;
            },
            this
        );
    },

    /**
     * What the idle rule is doing to this torrent, in a sentence.
     *
     * The grid's column has to stay short; here there is room to say why, so
     * it says which of the two clocks is running and what happens at the end
     * of it.
     */
    idleState: function (status) {
        var now = new Date().getTime() / 1000;
        var resumeAt = Number(status.idle_resume_at) || 0;
        if (resumeAt > now) {
            return String.format(
                _('Paused, resumes in {0}'),
                ftime(Math.round(resumeAt - now))
            );
        }
        var pauseAt = Number(status.idle_pause_at) || 0;
        if (pauseAt > now) {
            return String.format(
                _('Idle, pauses in {0} if a torrent is waiting'),
                ftime(Math.round(pauseAt - now))
            );
        }
        if (pauseAt > 0) {
            return _('Idle, pauses as soon as a torrent is waiting');
        }
        return _('Not idle');
    },

    /**
     * Whether the disk-space rule is the reason this torrent is stopped.
     *
     * Only two answers, because the rule only has two: it is holding this
     * torrent until there is room, or it is not holding it at all.
     */
    diskState: function (status) {
        return status.space_paused ? _('Waiting for room') : _('Not held');
    },

    /**
     * Where its files are and what the archive is doing about it, in full:
     * this row has the whole width, so a reason is never cut in half.
     */
    archiveState: function (status) {
        var esc = Ext.util.Format.htmlEncode;
        var target = status.archive_target;
        var note = status.archive_note ? esc(status.archive_note) : '';
        var what = {
            archiving: _('being moved to {0}'),
            syncing: _('on {0}, rclone is uploading it'),
            sync_error: _('on {0}'),
            archived: _('on {0}, seeding from the archive'),
            offline: _('on {0}, which is offline: paused until it answers'),
        }[status.archive_state];
        var line = what
            ? String.format(what, esc(target || _('its archive')))
            : _('on local disk');
        return note ? line + ' — ' + note : line;
    },

    /**
     * Which torrent this one cross-seeds. Its name is asked for once per
     * source and kept, rather than on every poll.
     */
    xseedState: function (status) {
        var source = status.xseed_of;
        if (!source) return _('No');
        this.sourceNames = this.sourceNames || {};
        var name = this.sourceNames[source];
        if (name === undefined) {
            this.sourceNames[source] = null;
            deluge.client.web.get_torrent_status(source, ['name'], {
                success: function (found) {
                    this.sourceNames[source] =
                        (found && found.name) || _('a torrent no longer here');
                },
                scope: this,
            });
        }
        return String.format(
            _('the same files as {0}'),
            Ext.util.Format.htmlEncode(name || source)
        );
    },

    onRequestComplete: function (status) {
        seeds =
            status.total_seeds > -1
                ? status.num_seeds + ' (' + status.total_seeds + ')'
                : status.num_seeds;
        peers =
            status.total_peers > -1
                ? status.num_peers + ' (' + status.total_peers + ')'
                : status.num_peers;
        last_seen_complete =
            status.last_seen_complete > 0.0
                ? fdate(status.last_seen_complete)
                : 'Never';
        completed_time =
            status.completed_time > 0.0 ? fdate(status.completed_time) : '';

        var data = {
            downloaded: fsize(status.total_done, true),
            uploaded: fsize(status.total_uploaded, true),
            share: status.ratio == -1 ? '&infin;' : status.ratio.toFixed(3),
            announce: ftime(status.next_announce),
            tracker_status: status.tracker_status,
            downspeed: status.download_payload_rate
                ? fspeed(status.download_payload_rate)
                : '0.0 KiB/s',
            upspeed: status.upload_payload_rate
                ? fspeed(status.upload_payload_rate)
                : '0.0 KiB/s',
            eta: status.eta < 0 ? '&infin;' : ftime(status.eta),
            pieces: status.num_pieces + ' (' + fsize(status.piece_length) + ')',
            seeds: seeds,
            peers: peers,
            avail: status.distributed_copies.toFixed(3),
            active_time: ftime(status.active_time),
            seeding_time: ftime(status.seeding_time),
            seed_rank: status.seed_rank,
            time_added: fdate(status.time_added),
            last_seen_complete: last_seen_complete,
            completed_time: completed_time,
            time_since_transfer: ftime(status.time_since_transfer),
        };
        data.auto_managed = _(status.is_auto_managed ? 'True' : 'False');
        data.idle_state = this.idleState(status);
        data.disk_state = this.diskState(status);
        data.archive_state = this.archiveState(status);
        data.xseed_state = this.xseedState(status);

        var translate_tracker_status = {
            Error: _('Error'),
            Warning: _('Warning'),
            'Announce OK': _('Announce OK'),
            'Announce Sent': _('Announce Sent'),
        };
        for (var key in translate_tracker_status) {
            if (data.tracker_status.indexOf(key) != -1) {
                data.tracker_status = data.tracker_status.replace(
                    key,
                    translate_tracker_status[key]
                );
                break;
            }
        }

        data.downloaded +=
            ' (' +
            (status.total_payload_download
                ? fsize(status.total_payload_download)
                : '0.0 KiB') +
            ')';
        data.uploaded +=
            ' (' +
            (status.total_payload_upload
                ? fsize(status.total_payload_upload)
                : '0.0 KiB') +
            ')';

        for (var field in this.fields) {
            this.fields[field].innerHTML = data[field];
            // The full text on hover, for a value its column cuts short.
            this.fields[field].title = this.fields[field].textContent;
        }
        var label = Deluge.archiveLabel(status) || _(status.state);
        var text =
            label +
            ' ' +
            (status.progress >= 100 ? '100%' : status.progress.toFixed(2) + '%');
        this.progressBar.updateProgress(status.progress / 100.0, text);
    },
});
