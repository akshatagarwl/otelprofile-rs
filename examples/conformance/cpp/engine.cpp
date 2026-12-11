// C++ the profilers must unwind and demangle: a namespace, a class template
// and a virtual call, compiled like a release C++ library (-O2).
#include <cstdint>
#include <ctime>

namespace conf {
namespace detail {

static std::uint64_t thread_cpu_ns() {
  timespec ts;
  clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
  return std::uint64_t(ts.tv_sec) * 1000000000u + std::uint64_t(ts.tv_nsec);
}

__attribute__((noinline)) std::uint64_t cpp_spin(std::uint64_t budget_ns) {
  volatile std::uint64_t x = 1;
  std::uint64_t start = thread_cpu_ns();
  while (thread_cpu_ns() - start < budget_ns) {
    for (int i = 0; i < 2000; i++) x = x * 6364136223846793005u + 1;
  }
  return x;
}

}  // namespace detail

class Operator {
 public:
  virtual ~Operator() = default;
  virtual std::uint64_t execute(std::uint64_t budget_ns) = 0;
};

template <typename T>
class Engine final : public Operator {
 public:
  __attribute__((noinline)) std::uint64_t execute(std::uint64_t budget_ns) override {
    return detail::cpp_spin(budget_ns) + sizeof(T);
  }
};

}  // namespace conf

extern "C" __attribute__((noinline)) std::uint64_t conf_cpp_run(std::uint64_t budget_ns) {
  static conf::Engine<int> engine;
  conf::Operator* op = &engine;
  // Not a tail call, so this frame stays on the stack under execute.
  volatile std::uint64_t r = op->execute(budget_ns);
  return r + 1;
}
