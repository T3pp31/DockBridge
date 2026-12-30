#include <libsecret/secret.h>
#include <string.h>

static const char *const service = "com.dockbridge";
static const char *const account = "profile.00000000-0000-0000-0000-000000000000.password";

static GHashTable *attributes_for(const char *username)
{
    GHashTable *attributes = g_hash_table_new(g_str_hash, g_str_equal);
    g_hash_table_insert(attributes, (gpointer) "service", (gpointer) service);
    g_hash_table_insert(attributes, (gpointer) "username", (gpointer) username);
    return attributes;
}

static void seed(const char *username, const char *password)
{
    GHashTable *attributes = attributes_for(username);
    gchar *label = g_strdup_printf("keyring:%s@%s", username, service);
    /* INVARIANT: Store 1.0.1 used these attributes, label, default collection and binary content type even for passwords. */
    SecretValue *value = secret_value_new(password, -1, "application/octet-stream");
    GError *error = NULL;
    if (!secret_service_store_sync(NULL, NULL, attributes, SECRET_COLLECTION_DEFAULT, label, value, NULL, &error))
        g_error("Could not create fixture item: %s", error ? error->message : "unknown error");
    secret_value_unref(value);
    g_free(label);
    g_hash_table_unref(attributes);
}

static void verify(void)
{
    GHashTable *attributes = attributes_for(account);
    GError *error = NULL;
    SecretValue *value = secret_service_lookup_sync(NULL, NULL, attributes, NULL, &error);
    if (!value)
        g_error("Could not read updated fixture item: %s", error ? error->message : "no item");
    gsize size;
    const gchar *bytes = secret_value_get(value, &size);
    const char expected[] = "updated-fixture-password";
    if (size != sizeof(expected) - 1 || memcmp(bytes, expected, size) != 0)
        g_error("Updated fixture item did not match");
    secret_value_unref(value);
    g_hash_table_unref(attributes);
}

int main(int argc, char **argv)
{
    const char *fixture_bus = g_getenv("DOCKBRIDGE_SECRET_SERVICE_FIXTURE_BUS");
    if (!fixture_bus || !g_str_has_prefix(fixture_bus, "unix:") ||
        g_strcmp0(fixture_bus, g_getenv("DBUS_SESSION_BUS_ADDRESS")) != 0)
        g_error("Run this helper only in scripts/test-linux-secret-service.sh");

    if (argc == 2 && strcmp(argv[1], "seed") == 0) {
        seed(account, "old-fixture-password");
        seed("encryption-key.profiles.master-key", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    } else if (argc == 2 && strcmp(argv[1], "verify") == 0) {
        verify();
    } else {
        return 1;
    }
    return 0;
}
