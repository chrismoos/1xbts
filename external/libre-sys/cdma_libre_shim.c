#include <stdint.h>
#include <errno.h>
#include <string.h>

#include <re.h>

#include "cdma_libre_shim.h"

static int provide_desc(struct cdma_libre_sipsess_ctx *ctx, struct mbuf **descp)
{
	if (!ctx || !ctx->handlers || !ctx->handlers->desc)
		return EINVAL;

	return ctx->handlers->desc(ctx->arg, descp);
}

#ifdef CDMA_LIBRE_SIPSESS_CONNECT_HAS_DESC_HANDLER
static int desc_handler(struct mbuf **descp, const struct sa *src,
			const struct sa *dst, void *arg)
{
	(void)src;
	(void)dst;

	return provide_desc(arg, descp);
}
#endif

/* Without an offer handler libre answers a re-INVITE with 488, so both
 * directions install this one. */
static int remote_offer_handler(struct mbuf **descp, const struct sip_msg *msg,
				void *arg)
{
	struct cdma_libre_sipsess_ctx *ctx = arg;
	const uint8_t *body = NULL;
	size_t body_len = 0;

	if (msg && msg->mb) {
		body = mbuf_buf(msg->mb);
		body_len = mbuf_get_left(msg->mb);
	}

	if (ctx && ctx->handlers && ctx->handlers->offer)
		return ctx->handlers->offer(ctx->arg, body, body_len, descp);

	return provide_desc(ctx, descp);
}

static int auth_handler(char **username, char **password, const char *realm,
			void *arg)
{
	struct cdma_libre_sipsess_ctx *ctx = arg;

	if (!ctx || !ctx->handlers || !ctx->handlers->auth)
		return EINVAL;

	return ctx->handlers->auth(ctx->arg, realm, username, password);
}

static void trace_handler(bool tx, enum sip_transp tp, const struct sa *src,
			  const struct sa *dst, const uint8_t *pkt, size_t len,
			  void *arg)
{
	struct cdma_libre_sip_ctx *ctx = arg;

	if (ctx && ctx->trace)
		ctx->trace(ctx->arg, tx ? 1 : 0, tp, src, dst, pkt, len);
}

#ifdef CDMA_LIBRE_HAS_SIPREG
static int reg_auth_handler(char **username, char **password,
			    const char *realm, void *arg)
{
	struct cdma_libre_sipreg_ctx *ctx = arg;

	if (!ctx || !ctx->handlers || !ctx->handlers->auth)
		return EINVAL;

	return ctx->handlers->auth(ctx->arg, realm, username, password);
}

static void reg_response_handler(int err, const struct sip_msg *msg, void *arg)
{
	struct cdma_libre_sipreg_ctx *ctx = arg;
	const uint8_t *reason = NULL;
	size_t reason_len = 0;
	uint16_t scode = 0;

	if (msg) {
		scode = msg->scode;
		reason = (const uint8_t *)msg->reason.p;
		reason_len = msg->reason.l;
	}

	if (ctx && ctx->handlers && ctx->handlers->response)
		ctx->handlers->response(ctx->arg, err, scode, reason,
					reason_len);

	if (err == 0 && msg && scode >= 200 && scode < 300 && ctx &&
	    ctx->sip && ctx->keepalive_interval_secs > 0 && !ctx->keepalive) {
		(void)sip_keepalive_start(&ctx->keepalive, ctx->sip, msg,
					  ctx->keepalive_interval_secs,
					  NULL, NULL);
	}
}
#endif

static int answer_handler(const struct sip_msg *msg, void *arg)
{
	struct cdma_libre_sipsess_ctx *ctx = arg;
	const uint8_t *body = NULL;
	size_t body_len = 0;
	uint16_t scode = 0;

	if (msg) {
		scode = msg->scode;
		if (msg->mb) {
			body = mbuf_buf(msg->mb);
			body_len = mbuf_get_left(msg->mb);
		}
	}

	if (ctx && ctx->handlers && ctx->handlers->answer)
		ctx->handlers->answer(ctx->arg, scode, body, body_len);

	return 0;
}

static void progress_handler(const struct sip_msg *msg, void *arg)
{
	struct cdma_libre_sipsess_ctx *ctx = arg;
	const uint8_t *body = NULL;
	size_t body_len = 0;
	uint16_t scode = msg ? msg->scode : 0;

	if (msg && msg->mb) {
		body = mbuf_buf(msg->mb);
		body_len = mbuf_get_left(msg->mb);
	}

	if (ctx && ctx->handlers && ctx->handlers->progress)
		ctx->handlers->progress(ctx->arg, scode, body, body_len);
}

static void established_handler(const struct sip_msg *msg, void *arg)
{
	struct cdma_libre_sipsess_ctx *ctx = arg;
	uint16_t scode = msg ? msg->scode : 0;

	if (ctx && ctx->handlers && ctx->handlers->established)
		ctx->handlers->established(ctx->arg, scode);
}

static void close_handler(int err, const struct sip_msg *msg, void *arg)
{
	struct cdma_libre_sipsess_ctx *ctx = arg;
	uint16_t scode = msg ? msg->scode : 0;

	if (ctx && ctx->handlers && ctx->handlers->close)
		ctx->handlers->close(ctx->arg, err, scode);
}

static bool options_handler(const struct sip_msg *msg, void *arg)
{
	const uint16_t sip_status_ok = 200;

	if (pl_strcmp(&msg->met, "OPTIONS"))
		return false;

	sip_reply(arg, msg, sip_status_ok, "OK");
	return true;
}

int cdma_libre_sip_options_listen(struct sip_lsnr **listener, struct sip *sip)
{
	return sip_listen(listener, sip, true, options_handler, sip);
}

void cdma_libre_sip_options_deref(struct sip_lsnr *listener)
{
	mem_deref(listener);
}

static bool is_message_summary_event(const struct sip_msg *msg)
{
	const struct sip_hdr *hdr = sip_msg_hdr(msg, SIP_HDR_EVENT);
	struct pl package;

	if (!hdr)
		return false;
	if (re_regex(hdr->val.p, hdr->val.l, "[^; \t]+", &package))
		return false;
	return !pl_strcasecmp(&package, "message-summary");
}

static bool message_summary_handler(const struct sip_msg *msg, void *arg)
{
	struct cdma_libre_message_summary_ctx *ctx = arg;
	uint16_t scode;

	if (pl_strcmp(&msg->met, "NOTIFY") || !is_message_summary_event(msg))
		return false;

	scode = ctx->notify ? ctx->notify(ctx->arg, msg) : 500;
	(void)sip_reply(ctx->sip, msg, scode, scode < 300 ? "OK" : "Rejected");
	return true;
}

int cdma_libre_sip_message_summary_listen(
	struct sip_lsnr **listener, struct sip *sip,
	struct cdma_libre_message_summary_ctx *ctx)
{
	if (!listener || !sip || !ctx)
		return EINVAL;
	ctx->sip = sip;
	return sip_listen(listener, sip, true, message_summary_handler, ctx);
}

void cdma_libre_sip_message_summary_deref(struct sip_lsnr *listener)
{
	mem_deref(listener);
}

int cdma_libre_sip_alloc(struct sip **sipp, const char *software,
			 struct cdma_libre_sip_ctx *ctx)
{
	struct dnsc_conf dns_conf = {
		.query_hash_size = 16,
		.tcp_hash_size = 2,
		.conn_timeout = 10000,
		.idle_timeout = 30000,
#ifdef CDMA_LIBRE_DNSC_HAS_CACHE_TTL_MAX
		.cache_ttl_max = 1800,
#endif
#ifdef CDMA_LIBRE_DNSC_HAS_GETADDRINFO
		.getaddrinfo = true,
#endif
	};
	struct dnsc *dnsc = NULL;
	int err;

	err = dnsc_alloc(&dnsc, &dns_conf, NULL, 0);
	if (err)
		return err;

	err = sip_alloc(sipp, dnsc, 32, 32, 32, software, NULL, ctx);
	mem_deref(dnsc);

	if (err)
		return err;

	if (ctx && ctx->trace)
		sip_set_trace_handler(*sipp, trace_handler);

	return 0;
}

int cdma_libre_sip_transp_add(struct sip *sip, enum sip_transp tp,
			      const struct sa *laddr)
{
	return sip_transp_add(sip, tp, laddr);
}

void cdma_libre_sip_close(struct sip *sip, uint8_t force)
{
	sip_close(sip, force != 0);
}

void cdma_libre_sip_deref(struct sip *sip)
{
	mem_deref(sip);
}

int cdma_libre_sipreg_alloc(struct sipreg **regp, struct sip *sip,
			    const struct cdma_libre_registration *registration)
{
#ifdef CDMA_LIBRE_HAS_SIPREG
	sip_auth_h *authh;

	if (!registration || !registration->registrar_uri ||
	    !registration->to_uri || !registration->from_uri ||
	    !registration->contact_user || !registration->ctx)
		return EINVAL;

	registration->ctx->sip = sip;
	registration->ctx->keepalive = NULL;
	registration->ctx->keepalive_interval_secs =
		registration->keepalive_interval_secs;

	authh = registration->auth_enabled && registration->ctx->handlers &&
			registration->ctx->handlers->auth ?
			reg_auth_handler :
			NULL;

	return sipreg_alloc(regp, sip, registration->registrar_uri,
			    registration->to_uri, registration->from_name,
			    registration->from_uri, registration->expires,
			    registration->contact_user, NULL, 0, 0, authh,
			    registration->ctx, false, reg_response_handler,
			    registration->ctx, NULL, NULL);
#else
	(void)regp;
	(void)sip;
	(void)registration;
	return ENOSYS;
#endif
}

int cdma_libre_sipreg_send(struct sipreg *reg)
{
#ifdef CDMA_LIBRE_HAS_SIPREG
	return sipreg_send(reg);
#else
	(void)reg;
	return ENOSYS;
#endif
}

void cdma_libre_sipreg_keepalive_stop(struct cdma_libre_sipreg_ctx *ctx)
{
	if (ctx && ctx->keepalive) {
		mem_deref(ctx->keepalive);
		ctx->keepalive = NULL;
	}
}

void cdma_libre_sipreg_deref(struct sipreg *reg)
{
	mem_deref(reg);
}

int cdma_libre_sipsess_listen(struct sipsess_sock **sockp, struct sip *sip)
{
	return sipsess_listen(sockp, sip, 32, NULL, NULL);
}

void cdma_libre_sipsess_close_all(struct sipsess_sock *sock)
{
	sipsess_close_all(sock);
}

void cdma_libre_sipsess_sock_deref(struct sipsess_sock *sock)
{
	mem_deref(sock);
}

int cdma_libre_sipsess_connect(struct sipsess **sessp,
			       struct sipsess_sock *sock,
			       const struct cdma_libre_outbound_call *call)
{
	sip_auth_h *authh;

	if (!call || !call->to_uri || !call->from_uri || !call->contact_user ||
	    !call->ctx)
		return EINVAL;

	authh = call->auth_enabled && call->ctx->handlers &&
			call->ctx->handlers->auth ?
			auth_handler :
			NULL;

#ifdef CDMA_LIBRE_SIPSESS_CONNECT_HAS_DESC_HANDLER
	return sipsess_connect(sessp, sock, call->to_uri, call->from_name,
			       call->from_uri, call->contact_user, NULL, 0,
			       "application/sdp", authh, call->ctx, false,
#ifdef CDMA_LIBRE_SIPSESS_CONNECT_HAS_CALL_ID
			       call->call_id, desc_handler, remote_offer_handler,
#else
			       desc_handler, remote_offer_handler,
#endif
			       answer_handler, progress_handler,
#ifdef CDMA_LIBRE_HAS_SIPSESS_ESTAB_H
			       established_handler,
#endif
			       NULL, NULL, close_handler, call->ctx,
			       call->extra_headers ? "%s" : NULL,
			       call->extra_headers);
#else
	struct mbuf *desc = NULL;
	int err = provide_desc(call->ctx, &desc);
	if (err)
		return err;

	return sipsess_connect(sessp, sock, call->to_uri, call->from_name,
			       call->from_uri, call->contact_user, NULL, 0,
			       "application/sdp", desc, authh, call->ctx, false,
			       remote_offer_handler, answer_handler,
			       progress_handler,
#ifdef CDMA_LIBRE_HAS_SIPSESS_ESTAB_H
			       established_handler,
#endif
			       NULL, NULL, close_handler, call->ctx,
			       call->extra_headers ? "%s" : NULL,
			       call->extra_headers);
#endif
}

void cdma_libre_sipsess_abort(struct sipsess *sess)
{
#ifdef CDMA_LIBRE_HAS_SIPSESS_ABORT
	sipsess_abort(sess);
#else
	(void)sess;
#endif
}

int cdma_libre_sipsess_modify(struct sipsess *sess, struct mbuf *desc)
{
	int err;

	if (!sess || !desc) {
		mem_deref(desc);
		return EINVAL;
	}

	err = sipsess_modify(sess, desc);
	mem_deref(desc);
	return err;
}

void cdma_libre_sipsess_deref(struct sipsess *sess)
{
	mem_deref(sess);
}

/* ---- Inbound SIP support ---- */

static void inbound_conn_handler(const struct sip_msg *msg, void *arg)
{
	struct cdma_libre_inbound_sipsess_ctx *ctx = arg;

	if (ctx && ctx->handlers && ctx->handlers->invite)
		ctx->handlers->invite(ctx->arg, msg);
}

int cdma_libre_sipsess_listen_with_handler(
	struct sipsess_sock **sockp, struct sip *sip,
	struct cdma_libre_inbound_sipsess_ctx *ctx)
{
	sipsess_conn_h *connh = NULL;

	if (ctx && ctx->handlers && ctx->handlers->invite)
		connh = inbound_conn_handler;

	return sipsess_listen(sockp, sip, 32, connh, ctx);
}

int cdma_libre_sip_treply(struct sip *sip, const struct sip_msg *msg,
			  uint16_t scode, const char *reason)
{
	if (!sip || !msg)
		return EINVAL;

	return sip_treply(NULL, sip, msg, scode, reason ? reason : "");
}

int cdma_libre_sipsess_accept(struct sipsess **sessp,
			      struct sipsess_sock *sock,
			      const struct sip_msg *msg, uint16_t scode,
			      const char *reason, const char *contact_user,
			      struct mbuf *desc,
			      struct cdma_libre_sipsess_ctx *sess_ctx)
{
	if (!sessp || !sock || !msg || !contact_user || !sess_ctx)
		return EINVAL;

	return sipsess_accept(sessp, sock, msg, scode,
			      reason ? reason : "Trying", REL100_DISABLED,
			      contact_user, "application/sdp", desc, NULL,
			      NULL, false, remote_offer_handler,
			      answer_handler,
#ifdef CDMA_LIBRE_HAS_SIPSESS_ESTAB_H
			      established_handler,
#endif
			      NULL, NULL, close_handler, sess_ctx, NULL);
}

int cdma_libre_sipsess_answer(struct sipsess *sess, uint16_t scode,
			      const char *reason, struct mbuf *answer)
{
	if (!sess)
		return EINVAL;

	return sipsess_answer(sess, scode, reason ? reason : "OK", answer,
			      NULL);
}

int cdma_libre_sipsess_progress(struct sipsess *sess, uint16_t scode,
				const char *reason)
{
	if (!sess)
		return EINVAL;

	return sipsess_progress(sess, scode, reason ? reason : "",
				REL100_DISABLED, NULL, NULL);
}

int cdma_libre_sipsess_reject(struct sipsess *sess, uint16_t scode,
			      const char *reason)
{
	if (!sess)
		return EINVAL;

	return sipsess_reject(sess, scode, reason ? reason : "", NULL);
}

const struct sip_msg *cdma_libre_sip_msg_ref(const struct sip_msg *msg)
{
	if (!msg)
		return NULL;

	return mem_ref((void *)msg);
}

void cdma_libre_sip_msg_deref(const struct sip_msg *msg)
{
	if (msg)
		mem_deref((void *)msg);
}

static int copy_pl_str(const struct pl *p, char *out, size_t out_len)
{
	if (!out || out_len == 0)
		return -1;
	if (!p || p->l + 1 > out_len)
		return -1;
	if (p->p && p->l > 0)
		memcpy(out, p->p, p->l);
	out[p->l] = '\0';
	return (int)p->l;
}

int cdma_libre_sip_msg_ruri_user(const struct sip_msg *msg, char *out,
				 size_t out_len)
{
	if (!msg)
		return -1;
	return copy_pl_str(&msg->uri.user, out, out_len);
}

int cdma_libre_sip_msg_from_user(const struct sip_msg *msg, char *out,
				 size_t out_len)
{
	if (!msg)
		return -1;
	return copy_pl_str(&msg->from.uri.user, out, out_len);
}

int cdma_libre_sip_msg_to_user(const struct sip_msg *msg, char *out,
			       size_t out_len)
{
	if (!msg)
		return -1;
	return copy_pl_str(&msg->to.uri.user, out, out_len);
}

int cdma_libre_sip_msg_source_ip(const struct sip_msg *msg, char *out,
				 size_t out_len)
{
	int len;

	if (!msg || !out || !out_len)
		return -1;
	len = re_snprintf(out, out_len, "%j", &msg->src);
	return len >= 0 && (size_t)len < out_len ? len : -1;
}

int cdma_libre_sip_msg_from_display(const struct sip_msg *msg, char *out,
				    size_t out_len)
{
	if (!msg)
		return -1;
	return copy_pl_str(&msg->from.dname, out, out_len);
}

/* The value of the first header called `name`, compared without case. */
int cdma_libre_sip_msg_header(const struct sip_msg *msg, const char *name,
			      char *out, size_t out_len)
{
	const struct sip_hdr *hdr;

	if (!msg || !name)
		return -1;
	hdr = sip_msg_xhdr(msg, name);
	if (!hdr)
		return -1;
	return copy_pl_str(&hdr->val, out, out_len);
}

int cdma_libre_sip_msg_transaction(const struct sip_msg *msg, char *out,
                                  size_t out_len)
{
    int len;
    if (!msg || !out || !out_len)
        return -1;
    len = re_snprintf(out, out_len, "%r|%r|%u", &msg->callid,
                      &msg->via.branch, msg->cseq.num);
    return len >= 0 && (size_t)len < out_len ? len : -1;
}

int cdma_libre_sip_msg_body(const struct sip_msg *msg, uint8_t *out,
			    size_t out_len)
{
	size_t avail;

	if (!msg || !msg->mb)
		return -1;

	avail = mbuf_get_left(msg->mb);
	if (avail > out_len)
		return -1;
	if (avail > 0)
		memcpy(out, mbuf_buf(msg->mb), avail);
	return (int)avail;
}

struct mbuf *cdma_libre_mbuf_from_str(const char *value)
{
	struct mbuf *mb;
	int err;

	if (!value)
		return NULL;

	mb = mbuf_alloc(strlen(value) + 1);
	if (!mb)
		return NULL;

	err = mbuf_write_str(mb, value);
	if (err) {
		mem_deref(mb);
		return NULL;
	}

	mb->pos = 0;
	return mb;
}

void cdma_libre_mbuf_rewind(struct mbuf *mb)
{
	if (mb)
		mb->pos = 0;
}

int cdma_libre_strdup(char **dst, const char *src)
{
	return str_dup(dst, src);
}
