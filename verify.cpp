// Ground-truth dumper: reads a Realm file with the official realm-core and
// emits one JSON object per row in a canonical format, for comparison with
// the Rust reader's output.
#include <realm/group.hpp>
#include <realm/table.hpp>
#include <realm/obj.hpp>
#include <realm/list.hpp>

#include <cstdio>
#include <map>
#include <string>
#include <vector>

using namespace realm;

static std::string escape(const std::string& s)
{
    std::string out;
    for (unsigned char c : s) {
        switch (c) {
            case '"': out += "\\\""; break;
            case '\\': out += "\\\\"; break;
            case '\n': out += "\\n"; break;
            case '\r': out += "\\r"; break;
            case '\t': out += "\\t"; break;
            default:
                if (c < 0x20 || c > 0x7e) {
                    char buf[8];
                    std::snprintf(buf, sizeof buf, "\\u%04x", c);
                    out += buf;
                }
                else {
                    out += char(c);
                }
        }
    }
    return out;
}

int main(int argc, char** argv)
{
    if (argc != 2) {
        std::fprintf(stderr, "usage: %s <file.realm>\n", argv[0]);
        return 1;
    }

    Group group(argv[1]);

    for (TableKey key : group.get_table_keys()) {
        TableRef table = group.get_table(key);
        std::string name = table->get_name();
        size_t rows = table->size();

        for (size_t r = 0; r < rows; r++) {
            Obj obj = table->get_object(r);
            std::printf("{\"table\":\"%s\",\"row\":%zu,\"cols\":{", escape(name).c_str(), r);

            bool first = true;
            for (ColKey col : table->get_column_keys()) {
                std::string cname = table->get_column_name(col);
                if (cname.empty())
                    continue; // backlinks have no name

                std::printf("%s\"%s\":", first ? "" : ",", escape(cname).c_str());
                first = false;

                if (col.is_list()) {
                    LstBasePtr list = obj.get_listbase_ptr(col);
                    std::printf("[");
                    TableRef target = table->get_opposite_table(col);
                    for (size_t i = 0; i < list->size(); i++) {
                        if (i)
                            std::printf(",");
                        Mixed element = list->get_any(i);
                        if (element.is_null()) {
                            std::printf("null");
                            continue;
                        }
                        if (element.get_type() == type_Link) {
                            ObjKey k = element.get<ObjKey>();
                            if (!k) {
                                std::printf("null");
                                continue;
                            }
                            std::printf("{\"t\":\"%s\",\"r\":%zu}",
                                        escape(target->get_name()).c_str(),
                                        target->get_object_ndx(k));
                            continue;
                        }
                        if (element.get_type() == type_TypedLink) {
                            ObjLink link = element.get<ObjLink>();
                            if (!link) {
                                std::printf("null");
                                continue;
                            }
                            TableRef t2 = group.get_table(link.get_table_key());
                            std::printf("{\"t\":\"%s\",\"r\":%zu}",
                                        escape(t2->get_name()).c_str(),
                                        t2->get_object_ndx(link.get_obj_key()));
                            continue;
                        }
                        switch (element.get_type()) {
                            case type_Int:
                                std::printf("%lld", static_cast<long long>(element.get_int()));
                                break;
                            case type_Bool:
                                std::printf("%s", element.get_bool() ? "true" : "false");
                                break;
                            case type_String:
                                std::printf("\"%s\"", escape(element.get_string()).c_str());
                                break;
                            case type_Float:
                                std::printf("{\"f\":\"%.9g\"}", static_cast<double>(element.get_float()));
                                break;
                            case type_Double:
                                std::printf("{\"d\":\"%.17g\"}", element.get_double());
                                break;
                            default:
                                std::printf("\"<type %d>\"", int(element.get_type()));
                                break;
                        }
                    }
                    std::printf("]");
                    continue;
                }

                Mixed value = obj.get_any(col);
                if (value.is_null()) {
                    std::printf("null");
                    continue;
                }
                switch (value.get_type()) {
                    case type_Int:
                        std::printf("%lld", static_cast<long long>(value.get_int()));
                        break;
                    case type_Bool:
                        std::printf("%s", value.get_bool() ? "true" : "false");
                        break;
                    case type_String:
                        std::printf("\"%s\"", escape(value.get_string()).c_str());
                        break;
                    case type_Timestamp: {
                        Timestamp ts = value.get_timestamp();
                        std::printf("{\"s\":%lld,\"n\":%d}",
                                    static_cast<long long>(ts.get_seconds()),
                                    ts.get_nanoseconds());
                        break;
                    }
                    case type_Float:
                        std::printf("{\"f\":\"%.9g\"}",
                                    static_cast<double>(value.get_float()));
                        break;
                    case type_Double:
                        std::printf("{\"d\":\"%.17g\"}", value.get_double());
                        break;
                    case type_UUID: {
                        UUID uuid = value.get_uuid();
                        auto bytes = uuid.to_bytes();
                        char buf[33];
                        for (int i = 0; i < 16; i++)
                            std::snprintf(buf + i * 2, 3, "%02x", bytes[i]);
                        std::printf("\"%s\"", buf);
                        break;
                    }
                    case type_Link: {
                        ObjKey k = value.get<ObjKey>();
                        if (!k) {
                            std::printf("null");
                            break;
                        }
                        TableRef target = table->get_opposite_table(col);
                        std::printf("{\"t\":\"%s\",\"r\":%zu}",
                                    escape(target->get_name()).c_str(),
                                    target->get_object_ndx(k));
                        break;
                    }
                    default:
                        std::printf("\"<type %d>\"", int(value.get_type()));
                        break;
                }
            }
            std::printf("}}\n");
        }
    }
    return 0;
}
